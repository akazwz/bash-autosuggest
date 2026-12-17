{
  description = "Native GNU Readline history autosuggestions and real-time syntax highlighting for Bash";

  inputs = {
    nixpkgs.url = "github:NixOS/nixpkgs/nixpkgs-unstable";
  };

  outputs =
    { self, nixpkgs }:
    let
      systems = [
        "x86_64-linux"
        "aarch64-linux"
        "aarch64-darwin"
        "x86_64-darwin"
      ];
      forAllSystems = f: nixpkgs.lib.genAttrs systems (system: f nixpkgs.legacyPackages.${system});

      cargoToml = builtins.fromTOML (builtins.readFile ./Cargo.toml);

      mkPackage =
        pkgs:
        let
          inherit (pkgs) lib;
          # Upstream omits Cargo.lock (0 external crates); synthesize it so buildRustPackage works offline.
          cargoLockFile = pkgs.writeText "Cargo.lock" ''
            version = 4

            [[package]]
            name = "${cargoToml.package.name}"
            version = "${cargoToml.package.version}"
          '';
          msrv = cargoToml.package.rust-version or "0";
        in
        pkgs.rustPlatform.buildRustPackage {
          pname = cargoToml.package.name;
          version = cargoToml.package.version;

          src = lib.fileset.toSource {
            root = ./.;
            fileset = lib.fileset.unions [
              ./Cargo.toml
              ./build.rs
              ./src
            ];
          };

          cargoLock.lockFile = cargoLockFile;

          postPatch = ''
            install -m644 ${cargoLockFile} Cargo.lock
          ''
          + lib.optionalString (lib.versionOlder pkgs.rustc.version msrv) ''
            substituteInPlace Cargo.toml --replace-fail 'rust-version = "${msrv}"' 'rust-version = "${pkgs.rustc.version}"'
          '';

          meta = {
            description = cargoToml.package.description;
            homepage = "https://github.com/akazwz/bash-autosuggest";
            license = lib.licenses.mit;
            platforms = lib.platforms.unix;
          };
        };

      mkInitSnippet =
        pkgs:
        let
          pkg = mkPackage pkgs;
          so = "${pkg}/lib/libbash_autosuggest${pkgs.stdenv.hostPlatform.extensions.sharedLibrary}";
        in
        ''
          if [[ $- == *i* && ''${BASH_VERSINFO[0]} -ge 5 && -f "${so}" ]]; then
            enable -f "${so}" bash_autosuggest 2>/dev/null && bash_autosuggest
          fi
        '';
    in
    {
      packages = forAllSystems (pkgs: rec {
        bash-autosuggest = mkPackage pkgs;
        default = bash-autosuggest;
      });

      overlays.default = final: _: {
        bash-autosuggest = mkPackage final;
      };

      nixosModules.default =
        { pkgs, ... }:
        {
          programs.bash.interactiveShellInit = mkInitSnippet pkgs;
        };

      homeManagerModules.default =
        { pkgs, ... }:
        {
          programs.bash.initExtra = mkInitSnippet pkgs;
        };

      checks = forAllSystems (
        pkgs:
        let
          pkg = mkPackage pkgs;
          so = "${pkg}/lib/libbash_autosuggest${pkgs.stdenv.hostPlatform.extensions.sharedLibrary}";
        in
        {
          pty-e2e =
            pkgs.runCommandLocal "bash-autosuggest-pty-e2e"
              {
                nativeBuildInputs = [
                  pkgs.bashInteractive
                  pkgs.python3
                ];
              }
              ''
                python3 ${./tests/pty_e2e.py} --bash ${pkgs.lib.getExe pkgs.bashInteractive} ${so}
                touch "$out"
              '';
        }
      );

      devShells = forAllSystems (pkgs: {
        default = pkgs.mkShell {
          packages = with pkgs; [
            rustc
            cargo
            rustfmt
            clippy
            bashInteractive
            python3
          ];
        };
      });
    };
}
