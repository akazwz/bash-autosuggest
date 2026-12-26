//! Readline hook installation, zero-allocation ghost-text rendering, and keybinding wrappers.
//!
//! All Bash / Readline callbacks execute strictly on Bash's main thread, so state lives
//! in a single-thread `RefCell` with pre-allocated reusable buffers (zero heap allocation
//! on the per-keystroke hot path). All callbacks use fallible `try_borrow` / `try_borrow_mut`
//! so unexpected signal-handler re-entry can never panic or abort the host Bash process.

use std::cell::RefCell;
use std::ffi::{CStr, CString, c_char, c_int, c_void};

use crate::ffi::{
    ISFUNC, Keymap, RL_STATE_SUPPRESS_MASK, RTLD_DEFAULT, RlCommandFunc, RlCompletionFunc,
    RlHookFunc, RlIntVoidFunc, RlVintFunc, RlVoidFunc, dlsym, emacs_standard_keymap,
    executing_builtin, fflush, find_alias, find_function, find_shell_builtin, fwrite,
    get_string_value, history_length, history_list, rl_attempted_completion_function,
    rl_bind_keyseq_in_map, rl_deprep_term_function, rl_deprep_terminal, rl_display_prompt, rl_done,
    rl_end, rl_end_of_line, rl_forward_char, rl_forward_word, rl_function_of_keyseq_len,
    rl_get_keymap, rl_get_screen_size, rl_insert_text, rl_line_buffer, rl_newline, rl_outstream,
    rl_point, rl_pre_input_hook, rl_prep_term_function, rl_prep_terminal, rl_prompt,
    rl_readline_state, rl_redisplay, rl_redisplay_function, rl_variable_value, vi_insertion_keymap,
    vi_movement_keymap,
};
use crate::highlight::{
    CommandResolver, MAX_HIGHLIGHT_LEN, PathExecCache, Span, compute_repaint_plan,
    emit_move_to_line_start, highlight_line, parse_bool_env, render_highlighted_into,
};
use crate::suggest::{
    cursor_rows_from_prompt_start, find_suggestion_bytes, is_supported_term, next_word_prefix,
    remaining_line_columns, sanitize_sgr_style, truncate_to_columns,
};

const DEFAULT_SGR_STYLE: &str = "38;5;242";
const ERASE_TO_EOL: &[u8] = b"\x1b[K";

/// Key sequence + original binding snapshot for clean uninstall.
struct SavedBinding {
    keymap: Keymap,
    seq: &'static [u8],
    original: Option<RlCommandFunc>,
}

/// Original `ISFUNC` bindings captured per keymap so fallback calls preserve user config.
#[derive(Clone, Copy)]
struct KeymapFallbacks {
    right_arrow: Option<RlCommandFunc>,
    ctrl_f: Option<RlCommandFunc>,
    end_of_line: Option<RlCommandFunc>,
    alt_right: Option<RlCommandFunc>,
    alt_f: Option<RlCommandFunc>,
    newline: Option<RlCommandFunc>,
}

impl KeymapFallbacks {
    const fn empty() -> Self {
        Self {
            right_arrow: None,
            ctrl_f: None,
            end_of_line: None,
            alt_right: None,
            alt_f: None,
            newline: None,
        }
    }
}

enum BindingLookup {
    Unbound,
    Func(RlCommandFunc),
    /// Existing macro (`ISMACR`) or sub-keymap (`ISKMAP`) that we must not clobber.
    Other,
}

impl BindingLookup {
    fn as_func(&self) -> Option<RlCommandFunc> {
        match *self {
            Self::Func(f) => Some(f),
            Self::Unbound | Self::Other => None,
        }
    }
}

/// Readline symbols newer than the oldest supported Bash: `rl_mark_active_p` arrived in
/// Readline 8.1, while Bash 5.0 bundles Readline 8.0. Resolved at runtime via
/// `dlsym(RTLD_DEFAULT, ...)` so the library still loads where they are absent.
#[derive(Clone, Copy)]
struct DynamicSymbols {
    rl_mark_active_p: Option<RlIntVoidFunc>,
}

impl DynamicSymbols {
    const fn empty() -> Self {
        Self {
            rl_mark_active_p: None,
        }
    }

    /// Resolve optional symbols from the host Bash process.
    ///
    /// # Safety
    /// Must be called on Bash's main thread inside a loaded Bash process.
    unsafe fn resolve() -> Self {
        // SAFETY: `rl_mark_active_p` has the C signature `int rl_mark_active_p(void)`;
        // a null result (older Readline) is mapped to `None`.
        unsafe {
            let ptr = dlsym(RTLD_DEFAULT, c"rl_mark_active_p".as_ptr());
            Self {
                rl_mark_active_p: if ptr.is_null() {
                    None
                } else {
                    Some(std::mem::transmute::<*mut c_void, RlIntVoidFunc>(ptr))
                },
            }
        }
    }

    /// Returns `true` if Readline's active-region (e.g. bracketed paste) highlight is active.
    ///
    /// # Safety
    /// Must be called from Bash's main thread during a Readline callback.
    unsafe fn is_mark_active(&self) -> bool {
        if let Some(f) = self.rl_mark_active_p {
            // SAFETY: `rl_mark_active_p` is a Readline main-thread query function.
            unsafe { f() != 0 }
        } else {
            false
        }
    }
}

/// Returns `true` if the user enabled Readline's `horizontal-scroll-mode`.
///
/// # Safety
/// Must be called from Bash's main thread.
unsafe fn is_horizontal_scroll() -> bool {
    // SAFETY: `rl_variable_value` returns null or a NUL-terminated static string ("on"/"off"
    // for boolean variables) owned by Readline.
    unsafe {
        let value = rl_variable_value(c"horizontal-scroll-mode".as_ptr());
        !value.is_null() && CStr::from_ptr(value).to_bytes().eq_ignore_ascii_case(b"on")
    }
}

/// Zero-fork in-process command resolver backed by cached `$PATH` + Bash's own lookup tables.
struct BashResolver<'a> {
    path_cache: &'a mut PathExecCache,
    cstr_buf: &'a mut Vec<u8>,
}

impl BashResolver<'_> {
    /// Whether `word` names a Bash builtin, alias, or shell function in the live session.
    fn is_shell_command(&mut self, word: &str) -> bool {
        if word.as_bytes().contains(&0) {
            return false;
        }
        self.cstr_buf.clear();
        self.cstr_buf.extend_from_slice(word.as_bytes());
        self.cstr_buf.push(0);
        let name = self.cstr_buf.as_ptr().cast::<c_char>();
        // SAFETY: `name` is NUL-terminated; Bash's lookup functions only read it and are
        // invoked synchronously on Bash's main thread.
        unsafe {
            find_shell_builtin(name).is_some()
                || !find_alias(name).is_null()
                || !find_function(name).is_null()
        }
    }
}

impl CommandResolver for BashResolver<'_> {
    fn command_exists(&mut self, word: &str) -> bool {
        if word.is_empty() {
            return false;
        }
        if self.path_cache.has_executable(word) {
            return true;
        }
        if word.contains('/') {
            return false;
        }
        self.is_shell_command(word)
    }

    fn path_exists(&mut self, word: &str) -> bool {
        self.path_cache.check_path_exists(word)
    }
}

struct HookState {
    enabled: bool,
    highlight_enabled: bool,
    ghost_drawn: bool,
    last_screen_size: Option<(c_int, c_int)>,
    suggestion: String,
    out_buf: Vec<u8>,
    spans: Vec<Span>,
    cstr_buf: Vec<u8>,
    path_cache: Option<PathExecCache>,
    syms: DynamicSymbols,
    style: String,
    orig_redisplay: Option<RlVoidFunc>,
    orig_pre_input: Option<RlHookFunc>,
    orig_prep: Option<RlVintFunc>,
    orig_deprep: Option<RlVoidFunc>,
    orig_attempted_completion: Option<RlCompletionFunc>,
    emacs_fallbacks: KeymapFallbacks,
    vi_fallbacks: KeymapFallbacks,
    saved_bindings: Vec<SavedBinding>,
    bindings_installed: bool,
}

impl HookState {
    const fn new() -> Self {
        Self {
            enabled: false,
            highlight_enabled: true,
            ghost_drawn: false,
            last_screen_size: None,
            suggestion: String::new(),
            out_buf: Vec::new(),
            spans: Vec::new(),
            cstr_buf: Vec::new(),
            path_cache: None,
            syms: DynamicSymbols::empty(),
            style: String::new(),
            orig_redisplay: None,
            orig_pre_input: None,
            orig_prep: None,
            orig_deprep: None,
            orig_attempted_completion: None,
            emacs_fallbacks: KeymapFallbacks::empty(),
            vi_fallbacks: KeymapFallbacks::empty(),
            saved_bindings: Vec::new(),
            bindings_installed: false,
        }
    }

    fn style_str(&self) -> &str {
        if self.style.is_empty() {
            DEFAULT_SGR_STYLE
        } else {
            &self.style
        }
    }

    fn fallbacks_for(&self, active_map: Keymap, vi_ins_map: Keymap) -> KeymapFallbacks {
        if active_map == vi_ins_map {
            self.vi_fallbacks
        } else {
            self.emacs_fallbacks
        }
    }
}

thread_local! {
    static STATE: RefCell<HookState> = const { RefCell::new(HookState::new()) };
}

/// Read a shell variable (`PATH`, `HOME`, `TERM`, settings) as the live Bash session sees it.
///
/// Uses Bash's loadable-builtin API `get_string_value()` rather than `getenv()`: Bash keeps
/// variables in its own tables and only materializes the C `environ` for child processes, so
/// `getenv()` misses anything set after startup (e.g. `PATH` edits in `~/.bashrc`).
fn shell_env(name: &str) -> Option<String> {
    let name = CString::new(name).ok()?;
    // SAFETY: `name` is NUL-terminated; the returned pointer is either null or a NUL-terminated
    // string owned by Bash that stays valid until the variable is modified, and we copy it out
    // immediately on Bash's single main thread.
    unsafe {
        let value = get_string_value(name.as_ptr());
        if value.is_null() {
            None
        } else {
            CStr::from_ptr(value).to_str().ok().map(str::to_owned)
        }
    }
}

fn new_path_cache() -> PathExecCache {
    PathExecCache::new(shell_env)
}

fn load_style_from_env() -> String {
    if let Some(val) = shell_env("BASH_AUTOSUGGEST_STYLE")
        && let Some(clean) = sanitize_sgr_style(&val)
    {
        return clean.to_owned();
    }
    DEFAULT_SGR_STYLE.to_owned()
}

fn load_highlight_from_env() -> bool {
    shell_env("BASH_AUTOSUGGEST_HIGHLIGHT").is_none_or(|val| parse_bool_env(&val))
}

/// Write raw bytes to Readline's `rl_outstream` and flush immediately.
///
/// # Safety
/// Must be called from Bash's main thread while Readline is initialized.
unsafe fn write_rl_out(bytes: &[u8]) {
    if bytes.is_empty() {
        return;
    }
    // SAFETY: `rl_outstream` is managed by GNU Readline on Bash's main thread; we guard
    // against null before passing it to C `fwrite`/`fflush`.
    unsafe {
        let stream = rl_outstream;
        if !stream.is_null() {
            let _ = fwrite(bytes.as_ptr().cast::<c_void>(), 1, bytes.len(), stream);
            let _ = fflush(stream);
        }
    }
}

/// Clear any ghost text currently displayed at/after the cursor.
///
/// # Safety
/// Must be called from Bash's main thread while Readline is initialized.
unsafe fn clear_ghost_if_drawn() {
    let need_clear = STATE.with(|cell| {
        let Ok(mut st) = cell.try_borrow_mut() else {
            return false;
        };
        if st.ghost_drawn {
            st.ghost_drawn = false;
            true
        } else {
            false
        }
    });
    if need_clear {
        // SAFETY: Caller guarantees Readline main-thread context.
        unsafe { write_rl_out(ERASE_TO_EOL) };
    }
}

/// Search Bash's in-memory Readline history table and write the matching suffix into `dest`
/// without heap allocation (reuses `dest`'s existing capacity).
///
/// # Safety
/// Must be called from Bash's main thread while Readline history is initialized.
unsafe fn search_bash_history_into(prefix: &str, dest: &mut String) -> bool {
    dest.clear();
    // SAFETY: `history_length` and `history_list()` are owned by GNU Readline on Bash's
    // single main thread and remain valid for the duration of this synchronous callback.
    unsafe {
        let len = history_length;
        if len <= 0 {
            return false;
        }
        let list = history_list();
        if list.is_null() {
            return false;
        }

        let slice = std::slice::from_raw_parts(list, len as usize);
        let entries = slice.iter().rev().filter_map(|&entry_ptr| {
            if entry_ptr.is_null() {
                return None;
            }
            let line_ptr = (*entry_ptr).line;
            if line_ptr.is_null() {
                return None;
            }
            Some(CStr::from_ptr(line_ptr).to_bytes())
        });

        if let Some(suffix) = find_suggestion_bytes(prefix, entries) {
            dest.push_str(suffix);
            true
        } else {
            false
        }
    }
}

/// Borrow Readline's current line buffer (`0..rl_end`) as UTF-8 within a synchronous callback.
///
/// # Safety
/// Must be called from Bash's main thread during a Readline redisplay or keybinding callback.
unsafe fn with_current_line<R>(f: impl FnOnce(&str) -> R) -> Option<R> {
    // SAFETY: `rl_line_buffer` points to a valid buffer of at least `rl_end` bytes during
    // any synchronous Readline callback and is not mutated while `f` runs.
    let line = unsafe {
        let buf = rl_line_buffer;
        let end = rl_end;
        if buf.is_null() || end <= 0 {
            return None;
        }
        let bytes = std::slice::from_raw_parts(buf.cast::<u8>(), end as usize);
        std::str::from_utf8(bytes).ok()?
    };
    Some(f(line))
}

/// Borrow Readline's current display prompt bytes (`rl_display_prompt`, falling back to `rl_prompt`).
///
/// # Safety
/// Must be called from Bash's main thread during a synchronous Readline callback.
unsafe fn with_display_prompt_bytes<R>(f: impl FnOnce(&[u8]) -> R) -> R {
    // SAFETY: `rl_display_prompt` / `rl_prompt` are NUL-terminated C strings owned by
    // GNU Readline on Bash's main thread for the duration of this synchronous callback.
    let bytes = unsafe {
        let ptr = if !rl_display_prompt.is_null() {
            rl_display_prompt
        } else {
            rl_prompt
        };
        if ptr.is_null() {
            &[]
        } else {
            CStr::from_ptr(ptr).to_bytes()
        }
    };
    f(bytes)
}

/// Check whether Readline is in normal end-of-line editing state suitable for ghost text.
///
/// # Safety
/// Must be called from Bash's main thread.
unsafe fn should_suggest() -> bool {
    // SAFETY: Reading Readline globals on Bash's main thread.
    unsafe {
        if rl_done != 0 {
            return false;
        }
        if (rl_readline_state & RL_STATE_SUPPRESS_MASK) != 0 {
            return false;
        }
        let vi_cmd_map: Keymap = &raw mut vi_movement_keymap;
        if rl_get_keymap() == vi_cmd_map {
            return false;
        }
        rl_end > 0 && rl_point == rl_end
    }
}

/// Wrapped `rl_redisplay_function`:
/// 1. Clears previous ghost text before Readline paints (prevents residue on `←`,
///    Backspace, `Ctrl+R`, or non-matching keystrokes).
/// 2. Calls the original `rl_redisplay`.
/// 3. In a single flicker-free write: optionally repaints `rl_line_buffer` with
///    Bash syntax highlighting, and when at end-of-line appends the newest history
///    suffix in grey ghost text.
unsafe extern "C" fn custom_redisplay() {
    // SAFETY: Invoked directly by GNU Readline on Bash's main thread.
    unsafe {
        clear_ghost_if_drawn();

        // GNU Readline's `rl_resize_terminal()` only runs `_rl_redisplay_after_sigwinch()`
        // (which emits `\r` + line clear) when `rl_redisplay_function == rl_redisplay`.
        // Because we hook `rl_redisplay_function`, Readline jumps straight to
        // `rl_forced_update_display()` on SIGWINCH without moving the cursor back to
        // column 0 / prompt start. Detect screen size changes here and clear cleanly
        // before calling the original `rl_redisplay`.
        let mut rows: c_int = 0;
        let mut cols: c_int = 0;
        rl_get_screen_size(&mut rows, &mut cols);

        let resized = STATE.with(|cell| {
            let Ok(mut st) = cell.try_borrow_mut() else {
                return false;
            };
            if rl_done != 0 {
                st.last_screen_size = None;
                return false;
            }
            let prev = st.last_screen_size.replace((rows, cols));
            matches!(prev, Some(p) if p != (rows, cols)) && cols > 0
        });

        if resized {
            let point = rl_point.max(0) as usize;
            let up_rows = with_display_prompt_bytes(|prompt_bytes| {
                with_current_line(|line| {
                    let prefix_end = point.min(line.len());
                    let prefix = if line.is_char_boundary(prefix_end) {
                        &line[..prefix_end]
                    } else {
                        line
                    };
                    cursor_rows_from_prompt_start(prompt_bytes, prefix, cols as usize)
                })
                .unwrap_or_else(|| cursor_rows_from_prompt_start(prompt_bytes, "", cols as usize))
            });
            STATE.with(|cell| {
                if let Ok(mut st) = cell.try_borrow_mut() {
                    st.out_buf.clear();
                    st.out_buf.push(b'\r');
                    if up_rows > 0 {
                        use std::io::Write as _;
                        let _ = write!(st.out_buf, "\x1b[{up_rows}A");
                    }
                    st.out_buf.extend_from_slice(b"\x1b[J");
                    write_rl_out(&st.out_buf);
                }
            });
        }

        let orig = STATE.with(|cell| cell.try_borrow().ok().and_then(|st| st.orig_redisplay));
        if let Some(f) = orig {
            f();
        } else {
            rl_redisplay();
        }

        if rl_done != 0 || (rl_readline_state & RL_STATE_SUPPRESS_MASK) != 0 || rl_end <= 0 {
            STATE.with(|cell| {
                if let Ok(mut st) = cell.try_borrow_mut() {
                    st.suggestion.clear();
                    st.ghost_drawn = false;
                    if rl_done != 0 {
                        st.last_screen_size = None;
                    }
                }
            });
            return;
        }

        let can_suggest = should_suggest();
        let point = rl_point.max(0) as usize;
        let screen_cols = cols.max(0) as usize;

        let handled = with_current_line(|line| {
            with_display_prompt_bytes(|prompt_bytes| {
                STATE.with(|cell| {
                    let Ok(mut st) = cell.try_borrow_mut() else {
                        return;
                    };

                    let display_len = if can_suggest {
                        let avail_cols = remaining_line_columns(prompt_bytes, line, screen_cols);
                        if search_bash_history_into(line, &mut st.suggestion) {
                            truncate_to_columns(&st.suggestion, avail_cols).len()
                        } else {
                            0
                        }
                    } else {
                        st.suggestion.clear();
                        0
                    };

                    let repaint_plan = if st.highlight_enabled
                        && line.len() <= MAX_HIGHLIGHT_LEN
                        && !st.syms.is_mark_active()
                        && !is_horizontal_scroll()
                    {
                        compute_repaint_plan(prompt_bytes, line, point, screen_cols)
                    } else {
                        None
                    };

                    if let Some(plan) = repaint_plan {
                        let HookState {
                            path_cache,
                            cstr_buf,
                            spans,
                            suggestion,
                            out_buf,
                            style,
                            ghost_drawn,
                            ..
                        } = &mut *st;
                        let cache = path_cache.get_or_insert_with(new_path_cache);
                        let mut resolver = BashResolver {
                            path_cache: cache,
                            cstr_buf,
                        };
                        highlight_line(line, &mut resolver, spans);

                        let style_bytes = if style.is_empty() {
                            DEFAULT_SGR_STYLE.as_bytes()
                        } else {
                            style.as_bytes()
                        };

                        out_buf.clear();
                        out_buf.extend_from_slice(b"\x1b7");
                        emit_move_to_line_start(plan, out_buf);
                        render_highlighted_into(line, spans, out_buf);

                        if display_len > 0 {
                            out_buf.extend_from_slice(b"\x1b[K\x1b[");
                            out_buf.extend_from_slice(style_bytes);
                            out_buf.push(b'm');
                            out_buf.extend_from_slice(&suggestion.as_bytes()[..display_len]);
                            out_buf.extend_from_slice(b"\x1b[0m\x1b8");
                            *ghost_drawn = true;
                        } else {
                            out_buf.extend_from_slice(b"\x1b8");
                            *ghost_drawn = false;
                        }

                        write_rl_out(out_buf);
                    } else if display_len > 0 {
                        let HookState {
                            suggestion,
                            out_buf,
                            style,
                            ghost_drawn,
                            ..
                        } = &mut *st;
                        let style_bytes = if style.is_empty() {
                            DEFAULT_SGR_STYLE.as_bytes()
                        } else {
                            style.as_bytes()
                        };

                        out_buf.clear();
                        out_buf.extend_from_slice(b"\x1b[K\x1b7\x1b[");
                        out_buf.extend_from_slice(style_bytes);
                        out_buf.push(b'm');
                        out_buf.extend_from_slice(&suggestion.as_bytes()[..display_len]);
                        out_buf.extend_from_slice(b"\x1b[0m\x1b8");
                        *ghost_drawn = true;

                        write_rl_out(out_buf);
                    } else {
                        st.ghost_drawn = false;
                    }
                });
            });
        });

        if handled.is_none() {
            STATE.with(|cell| {
                if let Ok(mut st) = cell.try_borrow_mut() {
                    st.suggestion.clear();
                    st.ghost_drawn = false;
                }
            });
        }
    }
}

/// Wrapped `rl_prep_term_function`: install the redisplay hook only once Readline owns the
/// terminal for an editing session.
///
/// GNU Readline treats any custom `rl_redisplay_function` as "no terminal": while one is
/// installed, `_rl_init_terminal_io()` skips terminfo entirely and falls back to a dumb
/// terminal (no cursor-up, horizontal scrolling of long lines, bracketed paste and the active
/// region forced off for the rest of the session). That initialization runs on the first
/// `readline()` call — after `~/.bashrc` has loaded us — and again whenever Bash reassigns
/// `TERM`/`TERMINFO`/`TERMCAP` between prompts. Readline always calls the prep function after
/// initializing the terminal and the deprep function whenever it releases it (line accepted,
/// EOF, or a signal), so pairing the hook with prep/deprep guarantees terminal
/// initialization never observes it.
///
/// `read -e` also edits through Readline, but its input is data for a script rather than a
/// command: suggesting shell history there could leak or submit unrelated commands. Bash reads
/// commands only while no builtin is executing, so sessions started by one stay unhooked.
unsafe extern "C" fn custom_prep_terminal(meta_flag: c_int) {
    let (enabled, orig) = STATE.with(|cell| {
        cell.try_borrow()
            .map(|st| (st.enabled, st.orig_prep))
            .unwrap_or((false, None))
    });
    // SAFETY: Invoked by GNU Readline on Bash's main thread; `orig` was captured from
    // Readline's `rl_prep_term_function`.
    unsafe {
        if let Some(f) = orig {
            f(meta_flag);
        }
        if enabled && executing_builtin != 0 {
            // A `bind -x` command can run `read -e` while the outer prompt's hook is installed.
            rl_redisplay_function = STATE
                .with(|cell| cell.try_borrow().ok().and_then(|st| st.orig_redisplay))
                .or(Some(rl_redisplay));
        } else if enabled {
            rl_redisplay_function = Some(custom_redisplay);
            STATE.with(|cell| {
                if let Ok(mut st) = cell.try_borrow_mut()
                    && !st.bindings_installed
                {
                    install_bindings(&mut st);
                }
            });
            // Bash installs its completion function lazily on the first `readline()` call and
            // reinstalls it after signals (`bashline_reset`), and `read -e` swaps it out, so the
            // completion hook is (re)captured for every editing session rather than once.
            let current = rl_attempted_completion_function;
            if !is_custom_attempted_completion(current) {
                STATE.with(|cell| {
                    if let Ok(mut st) = cell.try_borrow_mut() {
                        st.orig_attempted_completion = current;
                    }
                });
                rl_attempted_completion_function = Some(custom_attempted_completion);
            }
        }
    }
}

/// Wrapped `rl_deprep_term_function`: restore the original redisplay function before Readline
/// hands the terminal back to Bash (see [`custom_prep_terminal`]).
unsafe extern "C" fn custom_deprep_terminal() {
    let (orig_redisplay, orig_deprep, orig_completion) = STATE.with(|cell| {
        cell.try_borrow()
            .map(|st| {
                (
                    st.orig_redisplay,
                    st.orig_deprep,
                    st.orig_attempted_completion,
                )
            })
            .unwrap_or((None, None, None))
    });
    // SAFETY: Invoked by GNU Readline on Bash's main thread; all pointers were captured from
    // Readline's own globals.
    unsafe {
        rl_redisplay_function = orig_redisplay.or(Some(rl_redisplay));
        if is_custom_attempted_completion(rl_attempted_completion_function) {
            rl_attempted_completion_function = orig_completion;
        }
        if let Some(f) = orig_deprep {
            f();
        }
    }
}

/// Reset per-prompt state cleanly at the start of every new Readline input cycle.
unsafe extern "C" fn custom_pre_input_hook() -> c_int {
    let mut rows: c_int = 0;
    let mut cols: c_int = 0;
    // SAFETY: Querying Readline screen size on Bash's main thread.
    unsafe { rl_get_screen_size(&mut rows, &mut cols) };

    let orig = STATE.with(|cell| {
        let Ok(mut st) = cell.try_borrow_mut() else {
            return None;
        };
        st.ghost_drawn = false;
        st.last_screen_size = if cols > 0 { Some((rows, cols)) } else { None };
        st.suggestion.clear();
        if st.highlight_enabled {
            let cache = st.path_cache.get_or_insert_with(new_path_cache);
            cache.invalidate_prompt_cache();
            cache.refresh_if_needed();
        }
        st.orig_pre_input
    });

    if let Some(f) = orig {
        // SAFETY: `orig` was captured from Readline's `rl_pre_input_hook`.
        unsafe { f() }
    } else {
        0
    }
}

/// Insert full suggestion into Readline if at end-of-line with an active suggestion.
/// Returns `true` if a suggestion was accepted.
unsafe fn try_accept_full() -> bool {
    // SAFETY: Called from Readline keybinding callbacks on Bash's main thread.
    unsafe {
        if !should_suggest() {
            return false;
        }
        let text_opt = STATE.with(|cell| {
            let Ok(mut st) = cell.try_borrow_mut() else {
                return None;
            };
            if st.suggestion.is_empty() {
                None
            } else {
                let cstr = CString::new(st.suggestion.as_str()).ok();
                st.suggestion.clear();
                cstr
            }
        });
        if let Some(cstr) = text_opt {
            clear_ghost_if_drawn();
            rl_insert_text(cstr.as_ptr());
            return true;
        }
        false
    }
}

/// Insert the next word of the active suggestion and immediately advance `st.suggestion`
/// so rapid repeated word accepts never duplicate text even if Readline defers redisplay.
unsafe fn try_accept_word() -> bool {
    // SAFETY: Called from Readline keybinding callbacks on Bash's main thread.
    unsafe {
        if !should_suggest() {
            return false;
        }
        let chunk_opt = STATE.with(|cell| {
            let Ok(mut st) = cell.try_borrow_mut() else {
                return None;
            };
            let word_len = next_word_prefix(&st.suggestion).len();
            if word_len == 0 {
                return None;
            }
            let cstr = CString::new(&st.suggestion[..word_len]).ok();
            if cstr.is_some() {
                st.suggestion.drain(..word_len);
            }
            cstr
        });
        if let Some(cstr) = chunk_opt {
            clear_ghost_if_drawn();
            rl_insert_text(cstr.as_ptr());
            return true;
        }
        false
    }
}

unsafe fn current_fallbacks() -> KeymapFallbacks {
    // SAFETY: Querying Readline keymap globals on Bash's main thread.
    let (active_map, vi_ins_map) = unsafe { (rl_get_keymap(), &raw mut vi_insertion_keymap) };
    STATE.with(|cell| {
        cell.try_borrow()
            .map(|st| st.fallbacks_for(active_map, vi_ins_map))
            .unwrap_or_else(|_| KeymapFallbacks::empty())
    })
}

/// Accept full suggestion when at end-of-line (`→`), otherwise original Right Arrow binding.
unsafe extern "C" fn accept_or_right_arrow(count: c_int, key: c_int) -> c_int {
    // SAFETY: Invoked by GNU Readline on Bash's main thread.
    unsafe {
        if try_accept_full() {
            return 0;
        }
        let orig = current_fallbacks().right_arrow;
        if let Some(f) = orig {
            f(count, key)
        } else {
            rl_forward_char(count, key)
        }
    }
}

/// Accept full suggestion when at end-of-line (`Ctrl+F`), otherwise original `Ctrl+F` binding.
unsafe extern "C" fn accept_or_ctrl_f(count: c_int, key: c_int) -> c_int {
    // SAFETY: Invoked by GNU Readline on Bash's main thread.
    unsafe {
        if try_accept_full() {
            return 0;
        }
        let orig = STATE.with(|cell| {
            cell.try_borrow()
                .ok()
                .and_then(|st| st.emacs_fallbacks.ctrl_f)
        });
        if let Some(f) = orig {
            f(count, key)
        } else {
            rl_forward_char(count, key)
        }
    }
}

/// Accept full suggestion when at end-of-line (`End`), otherwise move to end-of-line.
unsafe extern "C" fn accept_or_end_of_line(count: c_int, key: c_int) -> c_int {
    // SAFETY: Invoked by GNU Readline on Bash's main thread.
    unsafe {
        if try_accept_full() {
            return 0;
        }
        let orig = current_fallbacks().end_of_line;
        if let Some(f) = orig {
            f(count, key)
        } else {
            rl_end_of_line(count, key)
        }
    }
}

/// Accept one word of the suggestion when at end-of-line (`Alt+→`), otherwise forward-word.
unsafe extern "C" fn accept_word_or_alt_right(count: c_int, key: c_int) -> c_int {
    // SAFETY: Invoked by GNU Readline on Bash's main thread.
    unsafe {
        if try_accept_word() {
            return 0;
        }
        let orig = current_fallbacks().alt_right;
        if let Some(f) = orig {
            f(count, key)
        } else {
            rl_forward_word(count, key)
        }
    }
}

/// Accept one word of the suggestion when at end-of-line (`Alt+f`), otherwise original `Alt+f`.
unsafe extern "C" fn accept_word_or_alt_f(count: c_int, key: c_int) -> c_int {
    // SAFETY: Invoked by GNU Readline on Bash's main thread.
    unsafe {
        if try_accept_word() {
            return 0;
        }
        let orig = STATE.with(|cell| {
            cell.try_borrow()
                .ok()
                .and_then(|st| st.emacs_fallbacks.alt_f)
        });
        if let Some(f) = orig {
            f(count, key)
        } else {
            rl_forward_word(count, key)
        }
    }
}

/// Erase ghost text before executing the command on Enter so the executed line stays clean.
unsafe extern "C" fn clear_and_newline(count: c_int, key: c_int) -> c_int {
    // SAFETY: Invoked by GNU Readline on Bash's main thread.
    unsafe {
        clear_ghost_if_drawn();
        STATE.with(|cell| {
            if let Ok(mut st) = cell.try_borrow_mut() {
                st.suggestion.clear();
            }
        });

        let orig = current_fallbacks().newline;
        if let Some(f) = orig {
            f(count, key)
        } else {
            rl_newline(count, key)
        }
    }
}

/// Wrapped `rl_attempted_completion_function`: erase ghost text before Readline generates and
/// possibly lists completion matches, so candidate lists never leave residue.
///
/// Readline calls this at the start of every completion attempt, whichever command triggered it
/// (`complete`, `menu-complete`, `possible-completions`, ...). Hooking here instead of rebinding
/// Tab keeps the completion keys bound to Readline's own commands, which its "same command as
/// last time" checks on `rl_last_func` depend on.
unsafe extern "C" fn custom_attempted_completion(
    text: *const c_char,
    start: c_int,
    end: c_int,
) -> *mut *mut c_char {
    // SAFETY: Invoked by GNU Readline on Bash's main thread; `orig` was captured from
    // Readline's own `rl_attempted_completion_function` and receives the arguments unchanged.
    unsafe {
        clear_ghost_if_drawn();
        let orig = STATE.with(|cell| {
            cell.try_borrow_mut().ok().and_then(|mut st| {
                st.suggestion.clear();
                st.orig_attempted_completion
            })
        });
        match orig {
            Some(f) => f(text, start, end),
            None => std::ptr::null_mut(),
        }
    }
}

fn is_custom_attempted_completion(f: Option<RlCompletionFunc>) -> bool {
    f.is_some_and(|f| std::ptr::fn_addr_eq(f, custom_attempted_completion as RlCompletionFunc))
}

unsafe fn lookup_binding(keymap: Keymap, seq: &[u8]) -> BindingLookup {
    // SAFETY: `seq` is NUL-terminated static bytes; `keymap` is a valid Readline keymap.
    unsafe {
        let mut kind: c_int = -1;
        let len = seq.len().saturating_sub(1);
        let func = rl_function_of_keyseq_len(seq.as_ptr().cast::<c_char>(), len, keymap, &mut kind);
        match func {
            None => BindingLookup::Unbound,
            Some(f) if kind == ISFUNC => BindingLookup::Func(f),
            Some(_) => BindingLookup::Other,
        }
    }
}

unsafe fn bind_and_record(
    st: &mut HookState,
    keymap: Keymap,
    seq: &'static [u8],
    handler: RlCommandFunc,
) {
    // SAFETY: `seq` is NUL-terminated static bytes; `keymap` is a valid Readline keymap.
    unsafe {
        let original = match lookup_binding(keymap, seq) {
            BindingLookup::Unbound => None,
            BindingLookup::Func(f) => Some(f),
            // Never overwrite a user's custom macro (`ISMACR`) or prefix sub-keymap (`ISKMAP`).
            BindingLookup::Other => return,
        };
        st.saved_bindings.push(SavedBinding {
            keymap,
            seq,
            original,
        });
        rl_bind_keyseq_in_map(seq.as_ptr().cast::<c_char>(), Some(handler), keymap);
    }
}

unsafe fn capture_fallbacks(keymap: Keymap) -> KeymapFallbacks {
    // SAFETY: `keymap` is a valid Readline keymap on Bash's main thread.
    unsafe {
        KeymapFallbacks {
            right_arrow: lookup_binding(keymap, b"\x1b[C\0")
                .as_func()
                .or(Some(rl_forward_char)),
            ctrl_f: lookup_binding(keymap, b"\x06\0")
                .as_func()
                .or(Some(rl_forward_char)),
            end_of_line: lookup_binding(keymap, b"\x1b[F\0")
                .as_func()
                .or(Some(rl_end_of_line)),
            alt_right: lookup_binding(keymap, b"\x1b[1;3C\0")
                .as_func()
                .or(Some(rl_forward_word)),
            alt_f: lookup_binding(keymap, b"\x1bf\0")
                .as_func()
                .or(Some(rl_forward_word)),
            newline: lookup_binding(keymap, b"\r\0")
                .as_func()
                .or(Some(rl_newline)),
        }
    }
}

/// Capture the current bindings of the keys we wrap and bind our handlers over them.
///
/// Runs from [`custom_prep_terminal`] on the first editing session after enabling, i.e. after
/// `rl_initialize()` has read `~/.inputrc` / `/etc/inputrc`. Binding earlier (while `~/.bashrc`
/// loads us) would let the init file overwrite our handlers, and the user's own bindings for
/// these keys would never become the fallbacks.
///
/// # Safety
/// Must be called on Bash's main thread while Readline is initialized.
unsafe fn install_bindings(st: &mut HookState) {
    // SAFETY: Readline keymaps and binding APIs are used on Bash's main thread.
    unsafe {
        let emacs_map: Keymap = &raw mut emacs_standard_keymap;
        let vi_map: Keymap = &raw mut vi_insertion_keymap;

        st.emacs_fallbacks = capture_fallbacks(emacs_map);
        st.vi_fallbacks = capture_fallbacks(vi_map);

        // Shared arrow / End / Enter bindings for both emacs and vi-insert keymaps.
        // Completion keys are deliberately left alone: ghost text is cleared from
        // `custom_attempted_completion` instead, so Readline's `rl_last_func` checks
        // (second Tab lists matches, `menu-complete` cycles) keep seeing the real
        // completion command.
        for map in [emacs_map, vi_map] {
            bind_and_record(st, map, b"\x1b[C\0", accept_or_right_arrow);
            bind_and_record(st, map, b"\x1bOC\0", accept_or_right_arrow);
            bind_and_record(st, map, b"\x1b[F\0", accept_or_end_of_line);
            bind_and_record(st, map, b"\x1bOF\0", accept_or_end_of_line);
            bind_and_record(st, map, b"\x1b[1;3C\0", accept_word_or_alt_right);
            bind_and_record(st, map, b"\x1b[3C\0", accept_word_or_alt_right);
            bind_and_record(st, map, b"\r\0", clear_and_newline);
            bind_and_record(st, map, b"\n\0", clear_and_newline);
        }

        // Emacs-only shortcuts (`Ctrl+F`, `Alt+f`, and double-ESC arrow `\e\e[C`).
        // `\e\e[C` is intentionally excluded from `vi_insertion_keymap` so pressing ESC
        // in Vi insert mode never stalls on an ESC-ESC sub-keymap.
        bind_and_record(st, emacs_map, b"\x06\0", accept_or_ctrl_f);
        bind_and_record(st, emacs_map, b"\x1bf\0", accept_word_or_alt_f);
        bind_and_record(st, emacs_map, b"\x1b\x1b[C\0", accept_word_or_alt_right);
    }
    st.bindings_installed = true;
}

/// Enable autosuggest hooks and keybindings (idempotent; no-op on `TERM=dumb`).
pub fn enable() {
    let term = shell_env("TERM");
    if !is_supported_term(term.as_deref()) {
        return;
    }

    STATE.with(|cell| {
        let Ok(mut st) = cell.try_borrow_mut() else {
            return;
        };
        st.style = load_style_from_env();
        st.highlight_enabled = load_highlight_from_env();

        if st.highlight_enabled {
            let cache = st.path_cache.get_or_insert_with(new_path_cache);
            cache.refresh_if_needed();
        }

        if st.enabled {
            return;
        }

        // Pre-allocate reusable buffers once to keep per-keystroke redisplay allocation-free.
        if st.suggestion.capacity() < 256 {
            st.suggestion.reserve(256);
        }
        if st.out_buf.capacity() < 512 {
            st.out_buf.reserve(512);
        }
        if st.spans.capacity() < 64 {
            st.spans.reserve(64);
        }
        if st.cstr_buf.capacity() < 64 {
            st.cstr_buf.reserve(64);
        }

        // SAFETY: Called from Bash's builtin dispatcher on Bash's main thread.
        unsafe {
            st.syms = DynamicSymbols::resolve();

            let orig_r = match rl_redisplay_function {
                Some(f) if std::ptr::fn_addr_eq(f, custom_redisplay as RlVoidFunc) => {
                    Some(rl_redisplay as RlVoidFunc)
                }
                other => other.or(Some(rl_redisplay as RlVoidFunc)),
            };
            st.orig_redisplay = orig_r;
            // The redisplay hook itself is installed by `custom_prep_terminal` at the start of
            // the next editing session, never while Readline may (re)initialize the terminal.
            rl_redisplay_function = orig_r;

            st.orig_prep = match rl_prep_term_function {
                Some(f) if std::ptr::fn_addr_eq(f, custom_prep_terminal as RlVintFunc) => {
                    Some(rl_prep_terminal as RlVintFunc)
                }
                other => other,
            };
            rl_prep_term_function = Some(custom_prep_terminal);

            st.orig_deprep = match rl_deprep_term_function {
                Some(f) if std::ptr::fn_addr_eq(f, custom_deprep_terminal as RlVoidFunc) => {
                    Some(rl_deprep_terminal as RlVoidFunc)
                }
                other => other,
            };
            rl_deprep_term_function = Some(custom_deprep_terminal);

            st.orig_pre_input = match rl_pre_input_hook {
                Some(f) if std::ptr::fn_addr_eq(f, custom_pre_input_hook as RlHookFunc) => None,
                other => other,
            };
            rl_pre_input_hook = Some(custom_pre_input_hook);
        }

        st.enabled = true;
    });
}

/// Disable autosuggest hooks and restore all Readline callbacks and keybindings.
pub fn disable() {
    // SAFETY: Called from Bash's builtin dispatcher or unload hook on Bash's main thread.
    unsafe { clear_ghost_if_drawn() };

    STATE.with(|cell| {
        let Ok(mut st) = cell.try_borrow_mut() else {
            return;
        };
        if !st.enabled {
            return;
        }

        // SAFETY: Restoring original Readline function pointers and keymap entries on main thread.
        unsafe {
            rl_redisplay_function = st.orig_redisplay.take().or(Some(rl_redisplay));
            rl_pre_input_hook = st.orig_pre_input.take();
            rl_prep_term_function = st.orig_prep.take();
            rl_deprep_term_function = st.orig_deprep.take();
            let orig_completion = st.orig_attempted_completion.take();
            if is_custom_attempted_completion(rl_attempted_completion_function) {
                rl_attempted_completion_function = orig_completion;
            }

            st.bindings_installed = false;
            for saved in st.saved_bindings.drain(..).rev() {
                rl_bind_keyseq_in_map(
                    saved.seq.as_ptr().cast::<c_char>(),
                    saved.original,
                    saved.keymap,
                );
            }
        }

        st.suggestion.clear();
        st.ghost_drawn = false;
        st.last_screen_size = None;
        st.enabled = false;
    });
}

/// Toggle real-time Bash syntax highlighting at runtime.
pub fn set_highlight(enabled: bool) {
    STATE.with(|cell| {
        let Ok(mut st) = cell.try_borrow_mut() else {
            return;
        };
        st.highlight_enabled = enabled;
        if enabled {
            let cache = st.path_cache.get_or_insert_with(new_path_cache);
            cache.refresh_if_needed();
        }
    });
}

/// Return a human-readable status summary.
pub fn status() -> String {
    let (enabled, style, highlight) = STATE.with(|cell| {
        cell.try_borrow()
            .map(|st| (st.enabled, st.style_str().to_owned(), st.highlight_enabled))
            .unwrap_or_else(|_| (false, DEFAULT_SGR_STYLE.to_owned(), true))
    });
    // SAFETY: Reading `history_length` on Bash's main thread.
    let hist_len = unsafe { history_length };
    format!(
        "bash_autosuggest: {} (style=\"{}\", highlight={}, history_entries={})",
        if enabled { "enabled" } else { "disabled" },
        style,
        if highlight { "on" } else { "off" },
        hist_len
    )
}
