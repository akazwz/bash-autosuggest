#!/usr/bin/env python3
"""Live PTY end-to-end tests for the bash_autosuggest loadable builtin inside a real Bash 5.x."""

import argparse
import fcntl
import os
import pty
import re
import select
import shutil
import struct
import subprocess
import sys
import tempfile
import termios
import time

# Bash interpreter under test; resolved in main() from --bash or the first `bash` in PATH.
BASH = "bash"


def set_winsize(fd: int, rows: int, cols: int) -> None:
    fcntl.ioctl(fd, termios.TIOCSWINSZ, struct.pack("HHHH", rows, cols, 0, 0))


def read_until_idle(fd: int, idle: float = 0.25, max_wait: float = 4.0) -> tuple[bytes, float]:
    buf = b""
    start = time.monotonic()
    last = start
    while time.monotonic() - start < max_wait:
        r, _, _ = select.select([fd], [], [], 0.03)
        if r:
            try:
                chunk = os.read(fd, 4096)
            except OSError:
                break
            if not chunk:
                break
            buf += chunk
            last = time.monotonic()
        elif time.monotonic() - last >= idle:
            break
    return buf, last - start


def spawn_bash(
    so_path: str,
    hist_lines: list[str],
    cols: int = 80,
    term: str = "xterm-256color",
    rcfile: str | None = None,
    inputrc: str | None = None,
) -> tuple[int, int, str]:
    """Start an interactive Bash on a PTY and load the builtin.

    By default the builtin is loaded from the first prompt; with `rcfile` it is loaded from that
    startup file instead, i.e. before Readline initializes the terminal (the real ~/.bashrc path).
    """
    hist_fd, hist_path = tempfile.mkstemp(prefix="bash_autosuggest_hist_")
    with os.fdopen(hist_fd, "w", encoding="utf-8") as f:
        for line in hist_lines:
            f.write(line + "\n")

    pid, fd = pty.fork()
    if pid == 0:
        os.environ["TERM"] = term
        os.environ["HISTFILE"] = hist_path
        os.environ["HISTSIZE"] = "20000"
        os.environ["HISTFILESIZE"] = "20000"
        os.environ["PS1"] = "$ "
        if inputrc is not None:
            os.environ["INPUTRC"] = inputrc
        if rcfile:
            os.execv(BASH, [BASH, "--noprofile", "--rcfile", rcfile, "-i"])
        os.execv(BASH, [BASH, "--norc", "--noprofile", "-i"])

    set_winsize(fd, 24, cols)
    read_until_idle(fd, idle=0.3)

    setup = f"history -c; history -r {hist_path}"
    if not rcfile:
        setup += f"; enable -f {so_path} bash_autosuggest && bash_autosuggest"
    setup += "\n"
    os.write(fd, setup.encode())
    out, _ = read_until_idle(fd, idle=0.35)
    assert b"error" not in out.lower(), f"Failed to load builtin: {out!r}"
    return pid, fd, hist_path


def cleanup(pid: int, fd: int, hist_path: str) -> None:
    try:
        os.write(fd, b"\x03exit\n")
        time.sleep(0.1)
    except OSError:
        pass
    try:
        os.kill(pid, 9)
    except OSError:
        pass
    # Close the PTY master before reaping: on macOS a dying process blocks in tty close
    # until its pending output is drained, so waiting first would hang forever.
    try:
        os.close(fd)
    except OSError:
        pass
    try:
        os.waitpid(pid, 0)
    except OSError:
        pass
    try:
        os.unlink(hist_path)
    except OSError:
        pass


def test_core_interactions(so_path: str) -> None:
    history = [
        "echo hello world",
        "apt upgrade -y",
        "agy whoami --verbose",
        "agy   ",  # trailing spaces must NOT create invisible ghost suggestions
        "echo 中文测试内容很长很长很长",
    ]

    pid, fd, hist_path = spawn_bash(so_path, history, cols=80)
    try:
        # 1. Typing 'a' suggests 'gy whoami --verbose' (skipping 'agy   ' trailing spaces after 'agy').
        os.write(fd, b"a")
        out, dt = read_until_idle(fd, idle=0.15)
        assert b"\x1b[38;5;242mgy\x1b[0m" in out, f"Missing ghost text on 'a': {out!r}"
        print(f"[PASS] ghost text on 'a' ({dt * 1000:.1f} ms)")

        # Accept 'gy' via Right Arrow -> now buffer is 'agy'; trailing-space entry 'agy   '
        # is skipped, so it immediately suggests ' whoami --verbose'!
        os.write(fd, b"\x1b[C")
        out, _ = read_until_idle(fd, idle=0.15)
        assert b"gy" in out, f"Right Arrow did not insert 'gy': {out!r}"
        assert b"\x1b[38;5;242m whoami --verbose\x1b[0m" in out, (
            f"Trailing-space entry should be skipped in favor of ' whoami --verbose': {out!r}"
        )
        print("[PASS] Right Arrow accept + trailing-space history skipped")

        # 2. Alt+f accepts one word (' whoami'), then End accepts the rest (' --verbose').
        os.write(fd, b"\x1bf")
        out, _ = read_until_idle(fd, idle=0.15)
        assert b" whoami" in out and b"\x1b[38;5;242m --verbose\x1b[0m" in out, (
            f"Alt+f word accept failed: {out!r}"
        )
        os.write(fd, b"\x1b[F")
        out, _ = read_until_idle(fd, idle=0.15)
        assert b" --verbose" in out and b"\x1b[38;5;242m" not in out, (
            f"End key full accept failed: {out!r}"
        )
        print("[PASS] Alt+f partial accept + End key full accept")

        # Clear entire line.
        os.write(fd, b"\x05\x15")
        read_until_idle(fd, idle=0.15)

        # 3. Alt+Right partial word accept.
        os.write(fd, b"ap")
        out, _ = read_until_idle(fd, idle=0.15)
        assert b"\x1b[38;5;242mt upgrade -y\x1b[0m" in out, f"Missing ghost on 'ap': {out!r}"
        os.write(fd, b"\x1b[1;3C")
        out, _ = read_until_idle(fd, idle=0.15)
        assert b"t" in out and b"\x1b[38;5;242m upgrade -y\x1b[0m" in out, (
            f"Alt+Right failed: {out!r}"
        )
        print("[PASS] Alt+Right partial word accept")

        # 4. Left Arrow clears ghost cleanly.
        os.write(fd, b"\x1b[D")
        out, _ = read_until_idle(fd, idle=0.15)
        assert b"\x1b[K" in out and b"\x1b[38;5;242m" not in out, (
            f"Left Arrow did not clear ghost: {out!r}"
        )
        print("[PASS] Left Arrow clears ghost cleanly")

        # Clear entire line.
        os.write(fd, b"\x05\x15")
        read_until_idle(fd, idle=0.15)

        # 5. Backspace updates and clears ghost cleanly.
        os.write(fd, b"ap")
        read_until_idle(fd, idle=0.15)
        os.write(fd, b"\x7f")
        out, _ = read_until_idle(fd, idle=0.15)
        assert b"\x1b[38;5;242mgy\x1b[0m" in out, f"Ghost did not update on Backspace: {out!r}"
        os.write(fd, b"\x7f")
        out, _ = read_until_idle(fd, idle=0.15)
        assert b"\x1b[K" in out and b"\x1b[38;5;242m" not in out, (
            f"Ghost remained on empty line: {out!r}"
        )
        print("[PASS] Backspace updates and clears ghost cleanly")

        # 6. Ctrl+R suppresses and clears ghost text.
        os.write(fd, b"a")
        read_until_idle(fd, idle=0.15)
        os.write(fd, b"\x12")
        out, _ = read_until_idle(fd, idle=0.15)
        assert b"\x1b[K" in out and b"\x1b[38;5;242m" not in out, (
            f"Ctrl+R did not suppress ghost: {out!r}"
        )
        os.write(fd, b"\x07\x05\x15")
        read_until_idle(fd, idle=0.15)
        print("[PASS] Ctrl+R suppresses ghost cleanly")

        # 7. Tab clears ghost text cleanly.
        os.write(fd, b"echo")
        read_until_idle(fd, idle=0.15)
        os.write(fd, b"\t")
        out, _ = read_until_idle(fd, idle=0.2)
        assert b"\x1b[K" in out, f"Tab did not clear ghost: {out!r}"
        os.write(fd, b"\x05\x15")
        read_until_idle(fd, idle=0.15)
        print("[PASS] Tab clears ghost cleanly")

        # 8. Enter clears ghost text before executing.
        os.write(fd, b"echo")
        read_until_idle(fd, idle=0.15)
        os.write(fd, b"\r")
        out, _ = read_until_idle(fd, idle=0.2)
        assert b"\x1b[K" in out, f"Enter did not clear ghost: {out!r}"
        print("[PASS] Enter clears ghost before executing")

        # 9. Clean unload via enable -d.
        os.write(fd, b"bash_autosuggest status\n")
        out, _ = read_until_idle(fd, idle=0.2)
        assert b"bash_autosuggest: enabled" in out, f"Unexpected status: {out!r}"

        os.write(fd, b"enable -d bash_autosuggest\n")
        read_until_idle(fd, idle=0.2)
        os.write(fd, b"a")
        out, _ = read_until_idle(fd, idle=0.15)
        assert b"\x1b[38;5;242m" not in out, f"Ghost appeared after unload: {out!r}"
        print("[PASS] Clean unload via 'enable -d'")

        # 10. Narrow terminal column truncation (ASCII + CJK multibyte).
        os.write(fd, b"\x05\x15")
        os.write(fd, f"enable -f {so_path} bash_autosuggest && bash_autosuggest\n".encode())
        read_until_idle(fd, idle=0.2)
        set_winsize(fd, 24, 14)
        os.write(fd, b"ap")
        out, _ = read_until_idle(fd, idle=0.2)
        # '$ ' (2) + 'ap' (2) = col 4; cols=14 -> avail=9 -> 't upgrade'
        assert b"\x1b[38;5;242mt upgrade\x1b[0m" in out, f"Narrow truncation failed: {out!r}"
        print("[PASS] Narrow terminal ASCII column truncation")

        os.write(fd, b"\x05\x15")
        read_until_idle(fd, idle=0.15)
        set_winsize(fd, 24, 20)
        os.write(fd, "echo 中文测试".encode("utf-8"))
        out, _ = read_until_idle(fd, idle=0.2)
        # '$ ' (2) + 'echo 中文测试' (5 + 8 = 13) = 15 cols (19 UTF-8 bytes); cols=20 -> avail=4 -> '内容'
        assert "\x1b[38;5;242m内容\x1b[0m".encode("utf-8") in out, (
            f"Narrow CJK column truncation failed: {out!r}"
        )
        print("[PASS] Narrow terminal CJK column truncation")

        # 11. Rapid double Alt+f accepts two distinct words without duplicating.
        os.write(fd, b"\x05\x15")
        read_until_idle(fd, idle=0.15)
        set_winsize(fd, 24, 80)
        os.write(fd, b"agy")
        read_until_idle(fd, idle=0.15)
        os.write(fd, b"\x1bf\x1bf")
        out, _ = read_until_idle(fd, idle=0.2)
        assert b" whoami" in out and b" --verbose" in out, f"Rapid double Alt+f failed: {out!r}"
        assert b" whoami whoami" not in out, f"Rapid double Alt+f duplicated word: {out!r}"
        print("[PASS] Rapid double Alt+f accepts consecutive words cleanly")
    finally:
        cleanup(pid, fd, hist_path)


def test_vi_mode_and_style(so_path: str) -> None:
    history = ["echo hello_vi_mode", "git status --short"]
    pid, fd, hist_path = spawn_bash(so_path, history, cols=80)
    try:
        # Custom BASH_AUTOSUGGEST_STYLE + Vi editing mode.
        os.write(
            fd,
            b"set -o vi; export BASH_AUTOSUGGEST_STYLE='90'; bash_autosuggest; bash_autosuggest status\n",
        )
        out, _ = read_until_idle(fd, idle=0.25)
        assert b'style="90"' in out, f"Custom style not picked up: {out!r}"

        # Ghost text renders with custom style in vi insert mode and accepts via Right Arrow.
        os.write(fd, b"echo h")
        out, _ = read_until_idle(fd, idle=0.15)
        assert b"\x1b[90mello_vi_mode\x1b[0m" in out, f"Vi insert ghost failed: {out!r}"

        # Switching to vi command mode via ESC clears ghost text cleanly (after keyseq-timeout).
        os.write(fd, b"\x1b")
        out, _ = read_until_idle(fd, idle=0.7)
        assert b"\x1b[K" in out and b"\x1b[90m" not in out, (
            f"Vi ESC to command mode did not clear ghost: {out!r}"
        )

        # Back to insert mode on a new line and accept full suggestion with Right Arrow.
        os.write(fd, b"\x03")
        read_until_idle(fd, idle=0.15)
        os.write(fd, b"git s")
        read_until_idle(fd, idle=0.15)
        os.write(fd, b"\x1b[C")
        out, _ = read_until_idle(fd, idle=0.2)
        assert b"tatus --short" in out, f"Vi Right Arrow accept failed: {out!r}"
        print("[PASS] Vi mode & custom BASH_AUTOSUGGEST_STYLE")
    finally:
        cleanup(pid, fd, hist_path)


def test_dumb_term(so_path: str) -> None:
    pid, fd, hist_path = spawn_bash(so_path, ["agy whoami"], term="dumb")
    try:
        os.write(fd, b"a")
        out, _ = read_until_idle(fd, idle=0.15)
        assert b"\x1b[38;5;242m" not in out, f"Should not emit ANSI on TERM=dumb: {out!r}"
        print("[PASS] TERM=dumb safely skips ANSI ghost text")
    finally:
        cleanup(pid, fd, hist_path)


def test_syntax_highlighting(so_path: str) -> None:
    history = ["echo hello world", "definitely_not_a_cmd arg"]
    pid, fd, hist_path = spawn_bash(so_path, history, cols=80)
    try:
        # 1. Valid builtin ('echo'), flag ('-n'), string ('"hi $USER"'), pipe, comment.
        os.write(fd, b'echo -n "hi $USER" | cat # note')
        out, _ = read_until_idle(fd, idle=0.2)
        assert b"\x1b[32mecho\x1b[0m" in out, f"Builtin 'echo' not green: {out!r}"
        assert b"\x1b[36m-n\x1b[0m" in out, f"Option '-n' not cyan: {out!r}"
        assert b'\x1b[33m"hi \x1b[0m\x1b[36m$USER\x1b[0m\x1b[33m"\x1b[0m' in out, (
            f"String/variable highlighting failed: {out!r}"
        )
        assert b"\x1b[35m|\x1b[0m" in out, f"Pipe operator not magenta: {out!r}"
        assert b"\x1b[32mcat\x1b[0m" in out, f"External PATH command 'cat' not green: {out!r}"
        assert b"\x1b[90m# note\x1b[0m" in out, f"Comment not dim gray: {out!r}"
        print("[PASS] Syntax highlighting: builtin, PATH cmd, option, string, var, pipe, comment")

        # Clear line.
        os.write(fd, b"\x05\x15")
        read_until_idle(fd, idle=0.15)

        # 2. Invalid command highlighted red, existing path underlined.
        os.write(fd, f"definitely_not_a_cmd {hist_path}".encode())
        out, _ = read_until_idle(fd, idle=0.2)
        assert b"\x1b[31mdefinitely_not_a_cmd\x1b[0m" in out, (
            f"Invalid command not red: {out!r}"
        )
        assert f"\x1b[4m{hist_path}\x1b[0m".encode() in out, (
            f"Existing path not underlined: {out!r}"
        )
        print("[PASS] Syntax highlighting: invalid command (red) & existing path (underline)")

        # Clear line.
        os.write(fd, b"\x05\x15")
        read_until_idle(fd, idle=0.15)

        # 3. Runtime Bash alias & function detected in-process as valid (green).
        os.write(fd, b"alias my_test_alias='echo ok'; my_test_fn() { :; }\n")
        read_until_idle(fd, idle=0.2)

        os.write(fd, b"my_test_alias")
        out, _ = read_until_idle(fd, idle=0.15)
        assert b"\x1b[32mmy_test_alias\x1b[0m" in out, f"Alias not green: {out!r}"

        os.write(fd, b"\x05\x15")
        read_until_idle(fd, idle=0.15)

        os.write(fd, b"my_test_fn")
        out, _ = read_until_idle(fd, idle=0.15)
        assert b"\x1b[32mmy_test_fn\x1b[0m" in out, f"Function not green: {out!r}"
        print("[PASS] Syntax highlighting: live Bash aliases & shell functions")

        # PATH exported inside the running session (as ~/.bashrc does) must be honoured:
        # Bash keeps exported variables in its own tables, not the process environment.
        os.write(fd, b"\x05\x15")
        read_until_idle(fd, idle=0.15)
        with tempfile.TemporaryDirectory(prefix="bash_autosuggest_path_") as bin_dir:
            exe = os.path.join(bin_dir, "runtime_path_cmd")
            with open(exe, "w", encoding="utf-8") as f:
                f.write("#!/bin/sh\n")
            os.chmod(exe, 0o755)
            os.write(fd, f'export PATH="{bin_dir}:$PATH"\n'.encode())
            read_until_idle(fd, idle=0.2)
            os.write(fd, b"runtime_path_cmd")
            out, _ = read_until_idle(fd, idle=0.15)
            assert b"\x1b[32mruntime_path_cmd\x1b[0m" in out, (
                f"Command from runtime-exported PATH not green: {out!r}"
            )
            # A PATH directory created only later must be noticed at the next prompt.
            late_dir = os.path.join(bin_dir, "late")
            os.write(fd, f'\x05\x15PATH="$PATH:{late_dir}"\n'.encode())
            read_until_idle(fd, idle=0.2)
            os.mkdir(late_dir)
            shutil.copy(exe, os.path.join(late_dir, "late_path_cmd"))
            os.write(fd, b"\nlate_path_cmd")
            out, _ = read_until_idle(fd, idle=0.2)
            assert b"\x1b[32mlate_path_cmd\x1b[0m" in out, (
                f"Command in a PATH directory created later not green: {out!r}"
            )
        print("[PASS] Syntax highlighting: honours PATH exported inside the session")

        # Clear line.
        os.write(fd, b"\x05\x15")
        read_until_idle(fd, idle=0.15)

        # 4. Cursor in middle of line still highlights cleanly, and wrapped lines work.
        os.write(fd, b"echo foo")
        read_until_idle(fd, idle=0.15)
        os.write(fd, b"\x1b[D\x1b[D")
        out, _ = read_until_idle(fd, idle=0.15)
        assert b"\x1b[32mecho\x1b[0m" in out, f"Mid-line cursor lost highlighting: {out!r}"
        print("[PASS] Syntax highlighting preserved when cursor is mid-line")

        os.write(fd, b"\x05\x15")
        read_until_idle(fd, idle=0.15)
        set_winsize(fd, 24, 14)
        os.write(fd, b"echo 1234567890")
        out, _ = read_until_idle(fd, idle=0.2)
        assert b"\x1b[32mecho\x1b[0m" in out and b"1234567890" in out, (
            f"Wrapped line highlighting failed: {out!r}"
        )
        print("[PASS] Syntax highlighting on wrapped multi-row lines")

        # 5. Runtime toggle: `bash_autosuggest highlight off` disables syntax colors while keeping ghost text.
        set_winsize(fd, 24, 80)
        os.write(fd, b"\x05\x15")
        os.write(fd, b"bash_autosuggest highlight off && bash_autosuggest status\n")
        out, _ = read_until_idle(fd, idle=0.25)
        assert b"highlight=off" in out, f"Expected highlight=off in status: {out!r}"

        os.write(fd, b"echo ")
        out, _ = read_until_idle(fd, idle=0.15)
        assert b"\x1b[32mecho\x1b[0m" not in out, f"Highlight remained after highlight off: {out!r}"
        assert b"\x1b[38;5;242mhello world\x1b[0m" in out, (
            f"Ghost text should still work with highlight off: {out!r}"
        )

        # Re-enable highlight.
        os.write(fd, b"\x05\x15bash_autosuggest highlight on\n")
        read_until_idle(fd, idle=0.2)
        os.write(fd, b"echo ")
        out, _ = read_until_idle(fd, idle=0.15)
        assert b"\x1b[32mecho\x1b[0m" in out, f"Highlight did not resume after highlight on: {out!r}"
        print("[PASS] Runtime highlight off/on toggle preserves autosuggestions")
    finally:
        cleanup(pid, fd, hist_path)


def test_sigwinch_resize_clears_prompt(so_path: str) -> None:
    history = ["echo hello_resize"]
    pid, fd, hist_path = spawn_bash(so_path, history, cols=80)
    try:
        # Trigger SIGWINCH while idle at prompt; Readline redraw must emit CR + erase
        # before printing the prompt so it never duplicates on the same line.
        set_winsize(fd, 24, 100)
        out, _ = read_until_idle(fd, idle=0.25)
        assert b"\r\x1b[J" in out, f"Resize 80->100 missed CR+erase before redraw: {out!r}"

        # Shrink below prompt width then widen again.
        set_winsize(fd, 24, 30)
        out_narrow, _ = read_until_idle(fd, idle=0.25)
        assert b"\r" in out_narrow and b"\x1b[J" in out_narrow, (
            f"Resize 100->30 missed CR+erase: {out_narrow!r}"
        )

        set_winsize(fd, 24, 90)
        out_wide, _ = read_until_idle(fd, idle=0.25)
        assert b"\r\x1b[J" in out_wide, f"Resize 30->90 missed CR+erase: {out_wide!r}"

        # Also verify resize while typing mid-line keeps suggestion & highlight clean.
        os.write(fd, b"echo h")
        read_until_idle(fd, idle=0.15)
        set_winsize(fd, 24, 70)
        out_typing, _ = read_until_idle(fd, idle=0.25)
        assert b"\r" in out_typing and b"\x1b[J" in out_typing, (
            f"Resize while typing missed CR+erase: {out_typing!r}"
        )
        print("[PASS] SIGWINCH resize clears prompt cleanly without duplication")
    finally:
        cleanup(pid, fd, hist_path)


def assert_terminal_capabilities(fd: int, context: str) -> None:
    os.write(fd, b"\x05\x15bind -v | grep -E 'enable-bracketed-paste '\n")
    out, _ = read_until_idle(fd, idle=0.2)
    assert b"enable-bracketed-paste on" in out, (
        f"{context}: Readline fell back to a dumb terminal (bracketed paste off): {out!r}"
    )

    # Ghost text still renders.
    os.write(fd, b"git s")
    out, _ = read_until_idle(fd, idle=0.15)
    assert b"\x1b[38;5;242mtatus --short\x1b[0m" in out, f"{context}: missing ghost text: {out!r}"

    # A line longer than the terminal must wrap, not switch to horizontal scrolling ('<' marker).
    os.write(fd, b"\x05\x15")
    read_until_idle(fd, idle=0.15)
    set_winsize(fd, 24, 20)
    read_until_idle(fd, idle=0.2)
    os.write(fd, b"echo " + b"x" * 40)
    out, _ = read_until_idle(fd, idle=0.2)
    assert b"<" not in out, f"{context}: long line used horizontal scrolling: {out!r}"
    os.write(fd, b"\x05\x15")
    set_winsize(fd, 24, 80)
    read_until_idle(fd, idle=0.2)


def test_loaded_from_bashrc_keeps_terminal_capabilities(so_path: str) -> None:
    rc_fd, rc_path = tempfile.mkstemp(prefix="bash_autosuggest_rc_")
    with os.fdopen(rc_fd, "w", encoding="utf-8") as f:
        f.write(f"enable -f {so_path} bash_autosuggest && bash_autosuggest\n")
    pid, fd, hist_path = spawn_bash(so_path, ["git status --short"], cols=80, rcfile=rc_path)
    try:
        assert_terminal_capabilities(fd, "loaded from rcfile")
        # Reassigning TERM makes Bash re-run Readline's terminal initialization.
        os.write(fd, b"export TERM=xterm-256color\n")
        read_until_idle(fd, idle=0.2)
        assert_terminal_capabilities(fd, "after TERM reassignment")
        print("[PASS] Loading from ~/.bashrc keeps full terminal capabilities (incl. TERM change)")
    finally:
        cleanup(pid, fd, hist_path)
        os.unlink(rc_path)


def run_completion_session(so_path: str, rc_body: str, keys: bytes) -> bytes:
    """Type `echo <dir>/alpha_`, press `keys`, then Enter; return everything Bash printed.

    The directory holds three `alpha_*` files so completion is ambiguous, and history holds an
    `alpha_` command so ghost text is on screen when completion starts.
    """
    work = tempfile.mkdtemp(prefix="bash_autosuggest_comp_")
    for name in ("alpha_one", "alpha_three", "alpha_two"):
        open(os.path.join(work, name), "w").close()
    rc_fd, rc_path = tempfile.mkstemp(prefix="bash_autosuggest_rc_")
    with os.fdopen(rc_fd, "w", encoding="utf-8") as f:
        f.write(rc_body.replace("{so}", so_path) + "\n")
    # An empty INPUTRC pins Readline's stock completion behavior regardless of the host's
    # ~/.inputrc (e.g. show-all-if-ambiguous or colored-completion-prefix).
    pid, fd, hist_path = spawn_bash(
        so_path,
        [f"echo {work}/alpha_zzz_from_history"],
        cols=200,
        rcfile=rc_path,
        inputrc=os.devnull,
    )
    try:
        os.write(fd, f"echo {work}/alpha_".encode())
        out, _ = read_until_idle(fd, idle=0.2)
        assert b"zzz_from_history" in out, f"ghost text not shown before completion: {out!r}"
        transcript = b""
        for key in keys:
            os.write(fd, bytes([key]))
            chunk, _ = read_until_idle(fd, idle=0.25)
            transcript += chunk
        os.write(fd, b"\r")
        chunk, _ = read_until_idle(fd, idle=0.3)
        return transcript + chunk
    finally:
        cleanup(pid, fd, hist_path)
        os.unlink(rc_path)
        for name in os.listdir(work):
            os.unlink(os.path.join(work, name))
        os.rmdir(work)


def strip_ansi(data: bytes) -> bytes:
    return re.sub(rb"\x1b\[[0-9;?]*[A-Za-z]|\x1b[78]", b"", data)


def test_completion_keys_keep_readline_semantics(so_path: str) -> None:
    load = "enable -f {so} bash_autosuggest && bash_autosuggest"

    # Default `complete`: the second consecutive Tab lists every match.
    out = run_completion_session(so_path, load, b"\t\t")
    plain = strip_ansi(out)
    assert all(n in plain for n in (b"alpha_one", b"alpha_three", b"alpha_two")), (
        f"second Tab did not list matches: {out!r}"
    )
    assert b"\x1b[K" in out, f"completion did not erase ghost text first: {out!r}"
    print("[PASS] Second Tab lists all matches with ghost text erased")

    # `menu-complete` bound before and after loading: consecutive Tabs cycle through matches
    # (alpha_one -> alpha_three), and the accepted line is the second match.
    for order, rc in (
        ("before", "bind 'TAB: menu-complete'\n" + load),
        ("after", load + "\nbind 'TAB: menu-complete'"),
    ):
        out = run_completion_session(so_path, rc, b"\t\t")
        tail = strip_ansi(out).split(b"\r\n")
        assert any(line.endswith(b"/alpha_three") for line in tail), (
            f"menu-complete bound {order} loading did not cycle to the second match: {out!r}"
        )
        print(f"[PASS] menu-complete bound {order} loading cycles through matches")


def test_inputrc_bindings_do_not_override_accept_keys(so_path: str) -> None:
    """Readline reads the init file on the first prompt, after ~/.bashrc has loaded us.

    Bindings for the accept keys there (Debian's /etc/inputrc binds `\\e\\e[C`) must not
    replace our handlers; they become the fallbacks instead.
    """
    irc_fd, irc_path = tempfile.mkstemp(prefix="bash_autosuggest_inputrc_")
    with os.fdopen(irc_fd, "w", encoding="utf-8") as f:
        f.write('"\\e[C": forward-char\n"\\e\\e[C": forward-word\n')
    rc_fd, rc_path = tempfile.mkstemp(prefix="bash_autosuggest_rc_")
    with os.fdopen(rc_fd, "w", encoding="utf-8") as f:
        f.write(f"enable -f {so_path} bash_autosuggest && bash_autosuggest\n")
    try:
        for key, expected, label in (
            (b"\x1b[C", b"status --short", "Right Arrow accepts the suggestion"),
            (b"\x1b\x1b[C", b"status", "ESC ESC Right accepts one word"),
        ):
            pid, fd, hist_path = spawn_bash(
                so_path, ["echo status --short"], cols=120, rcfile=rc_path, inputrc=irc_path
            )
            try:
                os.write(fd, b"echo st")
                read_until_idle(fd, idle=0.2)
                os.write(fd, key)
                read_until_idle(fd, idle=0.2)
                os.write(fd, b"\r")
                out, _ = read_until_idle(fd, idle=0.3)
                lines = strip_ansi(out).replace(b"\r", b"").split(b"\n")
                assert expected in lines, f"{label} failed with inputrc bindings: {out!r}"
            finally:
                cleanup(pid, fd, hist_path)
        print("[PASS] ~/.inputrc bindings for accept keys do not override autosuggest")
    finally:
        os.unlink(irc_path)
        os.unlink(rc_path)


def test_read_e_is_left_alone(so_path: str) -> None:
    """`read -e` input is data, not a command: no history suggestions and no highlighting."""
    pid, fd, hist_path = spawn_bash(so_path, ["secretcmd --token abc"])
    ghost = b"\x1b[38;5;242mretcmd --token abc"

    def type_at_prompt(label: str) -> None:
        os.write(fd, b"sec")
        out, _ = read_until_idle(fd, idle=0.2)
        assert ghost in out, f"no suggestion at the prompt {label}: {out!r}"
        os.write(fd, b"\x05\x15")
        read_until_idle(fd, idle=0.15)

    try:
        type_at_prompt("before read -e")
        for command in ("read -e v", "eval 'read -e -p Name: v'", "f() { command read -e v; }; f"):
            os.write(fd, f" {command}\n".encode())
            read_until_idle(fd, idle=0.2)
            os.write(fd, b"sec")
            out, _ = read_until_idle(fd, idle=0.2)
            assert b"token" not in out and b"\x1b[31m" not in out, (
                f"{command!r} was suggested to or highlighted: {out!r}"
            )
            os.write(fd, b"\x1b[C\r")  # Right Arrow must not accept anything either.
            read_until_idle(fd, idle=0.2)
            os.write(fd, b' echo "<$v>"\n')
            out, _ = read_until_idle(fd, idle=0.2)
            assert b"\r<sec>\r\n" in out, f"{command!r} read the wrong value: {out!r}"
            type_at_prompt(f"after {command!r}")

        # Started from a `bind -x` command, i.e. nested inside a hooked prompt.
        os.write(fd, b" bind -x '\"\\C-g\": read -e v'\n")
        read_until_idle(fd, idle=0.2)
        os.write(fd, b"\x07")
        read_until_idle(fd, idle=0.2)
        os.write(fd, b"sec")
        out, _ = read_until_idle(fd, idle=0.2)
        assert b"sec" in out and b"token" not in out, f"nested read -e got a suggestion: {out!r}"
        os.write(fd, b"\r")
        read_until_idle(fd, idle=0.2)
        os.write(fd, b"\r")
        read_until_idle(fd, idle=0.2)
        type_at_prompt("after nested read -e")

        # Builtins left through Ctrl+C, a timeout or an error must not keep suggestions off.
        for command, keys in (
            ("read -e v", b"se\x03"),
            ("eval 'read -e v'", b"se\x03"),
            ("read -e -t 0.1 v", b""),
            ("eval 'echo ${nope:?unset}'", b""),
            ("eval 'if'", b""),
        ):
            os.write(fd, f" {command}\n".encode())
            read_until_idle(fd, idle=0.3)
            os.write(fd, keys)
            read_until_idle(fd, idle=0.3)
            type_at_prompt(f"after aborted {command!r}")
        print("[PASS] read -e gets no suggestions or highlighting; prompts keep both")
    finally:
        cleanup(pid, fd, hist_path)


def test_10k_history_stress(so_path: str) -> None:
    history = ["agy target-at-very-beginning"] + [f"cmd_{i} --arg={i}" for i in range(10_000)]
    pid, fd, hist_path = spawn_bash(so_path, history, cols=80)
    try:
        os.write(fd, b"a")
        out, dt = read_until_idle(fd, idle=0.15)
        assert b"\x1b[38;5;242mgy target-at-very-beginning\x1b[0m" in out, (
            f"10k history scan failed: {out!r}"
        )
        assert dt < 0.05, f"10k history scan too slow: {dt * 1000:.1f} ms"
        print(f"[PASS] 10,000-entry worst-case history scan ({dt * 1000:.2f} ms)")
    finally:
        cleanup(pid, fd, hist_path)


def resolve_bash(requested: str | None) -> str:
    path = requested or shutil.which("bash")
    if not path or not os.access(path, os.X_OK):
        sys.exit(f"bash not found: {requested or 'bash in PATH'}")
    path = os.path.abspath(path)
    version = subprocess.run(
        [path, "--norc", "--noprofile", "-c", 'echo "${BASH_VERSINFO[0]} $BASH_VERSION"'],
        check=True,
        capture_output=True,
        text=True,
    ).stdout.split()
    if int(version[0]) < 5:
        hint = " (install a modern Bash: brew install bash)" if sys.platform == "darwin" else ""
        sys.exit(f"{path} is Bash {version[1]}; bash-autosuggest requires Bash 5.x{hint}")
    print(f"Testing against {path} (Bash {version[1]})")
    return path


def main() -> int:
    global BASH
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("library", help="path to the built bash_autosuggest shared library")
    parser.add_argument("--bash", help="Bash 5.x interpreter to test (default: first bash in PATH)")
    args = parser.parse_args()

    BASH = resolve_bash(args.bash)
    so_path = os.path.abspath(args.library)
    test_core_interactions(so_path)
    test_vi_mode_and_style(so_path)
    test_dumb_term(so_path)
    test_syntax_highlighting(so_path)
    test_sigwinch_resize_clears_prompt(so_path)
    test_loaded_from_bashrc_keeps_terminal_capabilities(so_path)
    test_completion_keys_keep_readline_semantics(so_path)
    test_inputrc_bindings_do_not_override_accept_keys(so_path)
    test_read_e_is_left_alone(so_path)
    test_10k_history_stress(so_path)
    print("All PTY E2E tests passed!")
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
