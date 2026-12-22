{
  description = "3GPP Glue - one multi-role Rust service for the 3GPP tools";

  inputs.nixpkgs.url = "github:NixOS/nixpkgs/nixos-unstable";

  outputs =
    { self, nixpkgs }:
    let
      systems = [
        "x86_64-linux"
        "aarch64-linux"
      ];
      forAllSystems = f: nixpkgs.lib.genAttrs systems (system: f system nixpkgs.legacyPackages.${system});
      cargoToml = builtins.fromTOML (builtins.readFile ./Cargo.toml);
      version = cargoToml.workspace.package.version;
      lib = nixpkgs.lib;
    in
    {
      packages = forAllSystems (
        system: pkgs:
        let
          glue = pkgs.rustPlatform.buildRustPackage {
            pname = "glue";
            inherit version;
            src = lib.fileset.toSource {
              root = ./.;
              fileset = lib.fileset.unions [
                ./Cargo.toml
                ./Cargo.lock
                ./crates
                ./fixtures
                ./web/dist
              ];
            };
            cargoLock.lockFile = ./Cargo.lock;
            # The workspace uses rusqlite's bundled SQLite; keep nixpkgs' cargo
            # hook from switching libsqlite3-sys to pkg-config/system libsqlite3.
            dontCargoUseSystemLibs = true;
            cargoTestFlags = [
              "--workspace"
              "--locked"
            ];

            meta = {
              description = "Multi-role 3GPP Glue service (Hub, Specs, SCAS, Stats, SA3, Meetings)";
              license = lib.licenses.mit;
              mainProgram = "glue";
              platforms = systems;
            };
          };
        in
        {
          inherit glue;
          default = glue;
        }
      );

      apps = forAllSystems (
        system: _:
        let
          glue = self.packages.${system}.glue;
        in
        {
          default = {
            type = "app";
            program = "${glue}/bin/glue";
            meta.description = "Run the Glue multi-role service";
          };
          glue = {
            type = "app";
            program = "${glue}/bin/glue";
            meta.description = "Run the Glue multi-role service";
          };
        }
      );

      checks = forAllSystems (
        system: pkgs:
        let
          glue = self.packages.${system}.glue;

          evalSystem = lib.nixosSystem {
            system = system;
            modules = [
              self.nixosModules.default
              {
                system.stateVersion = "24.11";
                services.glue = {
                  enable = true;
                  hub = {
                    enable = true;
                    auth.operatorTokenFile = "/run/secrets/glue-hub-token";
                    meetingWindows = [
                      {
                        label = "SA3#123";
                        start = "2026-01-01";
                        end = "2026-01-02";
                      }
                    ];
                    peers = {
                      specs = "/run/glue/specs/internal.sock";
                    };
                  };
                  specs = {
                    enable = true;
                    auth.operatorTokenEnv = "GLUE_SPECS_OPERATOR_TOKEN";
                    extraEnvironmentFile = "/run/secrets/glue-specs.env";
                  };
                  scas = {
                    enable = true;
                    auth.operatorTokenFile = "/run/secrets/glue-scas-token";
                    publicListener = "127.0.0.1:18082";
                  };
                  stats.enable = true;
                  sa3 = {
                    enable = true;
                    auth.operatorTokenEnv = "GLUE_SA3_OPERATOR_TOKEN";
                  };
                  meetingsSupervisor = {
                    enable = true;
                    auth.operatorTokenFile = "/run/secrets/glue-supervisor-token";
                  };
                };
              }
            ];
          };
          evalConfig = evalSystem.config;
          etc = evalConfig.environment.etc;
          glueAssertions = evalConfig.services.glue._assertions;

          moduleEval =
            assert lib.assertMsg (lib.all (
              assertion: assertion.assertion
            ) glueAssertions) "services.glue assertions failed in the module-eval fixture";
            pkgs.runCommand "glue-module-eval"
              {
                hubConfig = etc."glue/hub.toml".source;
                specsConfig = etc."glue/specs.toml".source;
                scasConfig = etc."glue/scas.toml".source;
                statsConfig = etc."glue/stats.toml".source;
                sa3Config = etc."glue/sa3.toml".source;
                supervisorConfig = etc."glue/meetings-supervisor.toml".source;
                tmpfilesRules = pkgs.writeText "glue-tmpfiles-rules" (
                  lib.concatStringsSep "\n" evalConfig.systemd.tmpfiles.rules
                );
                serviceUnits = pkgs.writeText "glue-service-units" (
                  lib.concatStringsSep "\n" (builtins.attrNames evalConfig.systemd.services)
                );
                hubUser = evalConfig.systemd.services.glue-hub.serviceConfig.User;
                hubGroup = evalConfig.systemd.services.glue-hub.serviceConfig.Group;
                hubSupplementaryGroups = lib.concatStringsSep " " (
                  evalConfig.systemd.services.glue-hub.serviceConfig.SupplementaryGroups or [ ]
                );
                statsUser = evalConfig.systemd.services.glue-stats.serviceConfig.User;
              }
              ''
                set -euo pipefail
                mkdir -p "$out"
                cp "$hubConfig" "$out/hub.toml"
                cp "$specsConfig" "$out/specs.toml"
                cp "$scasConfig" "$out/scas.toml"
                cp "$statsConfig" "$out/stats.toml"
                cp "$sa3Config" "$out/sa3.toml"
                cp "$supervisorConfig" "$out/meetings-supervisor.toml"
                cp "$tmpfilesRules" "$out/tmpfiles.rules"
                cp "$serviceUnits" "$out/service-units"

                grep -Fxq 'glue-hub' "$out/service-units"
                grep -Fxq 'glue-specs' "$out/service-units"
                grep -Fxq 'glue-scas' "$out/service-units"
                grep -Fxq 'glue-stats' "$out/service-units"
                grep -Fxq 'glue-sa3' "$out/service-units"
                grep -Fxq 'glue-meetings-supervisor' "$out/service-units"
                if grep -Fxq 'glue-hub-daily' "$out/service-units"; then
                  echo "daily service must be disabled by default" >&2
                  exit 1
                fi

                test "$hubUser" = "glue-hub"
                test "$hubGroup" = "glue-hub"
                test "$statsUser" = "glue-stats"
                for group in glue-specs glue-scas glue-stats glue-sa3 glue-meetings-supervisor; do
                  case " $hubSupplementaryGroups " in
                    *" $group "*) ;;
                    *)
                      echo "hub is missing supplementary group $group" >&2
                      exit 1
                      ;;
                  esac
                done

                for role in hub specs scas stats sa3 meetings-supervisor; do
                  grep -Eq '^role = "'"$role"'"$' "$out/$role.toml"
                done
                grep -Eq '^state_dir = "/var/lib/glue/hub"$' "$out/hub.toml"
                grep -Eq '^public_listener = "unix:/run/glue/hub/public.sock"$' "$out/hub.toml"
                grep -Eq '^internal_listener = "/run/glue/hub/internal.sock"$' "$out/hub.toml"
                grep -Eq 'glue-hub-token' "$out/hub.toml"
                grep -Eq '^secure_cookie = true$' "$out/hub.toml"
                grep -Eq '^\[\[hub.meeting_windows\]\]$' "$out/hub.toml"
                grep -Fq 'label = "SA3#123"' "$out/hub.toml"
                grep -Eq '^\[hub.peers\]$' "$out/hub.toml"
                grep -Eq '^specs = "/run/glue/specs/internal.sock"$' "$out/hub.toml"
                grep -Eq 'GLUE_SPECS_OPERATOR_TOKEN' "$out/specs.toml"
                grep -Eq '^public_listener = "127.0.0.1:18082"$' "$out/scas.toml"
                grep -Eq 'GLUE_SA3_OPERATOR_TOKEN' "$out/sa3.toml"
                if grep -Eq '^public_listener' "$out/stats.toml"; then
                  echo "stats config must not have a public listener" >&2
                  exit 1
                fi
                if grep -Eq '^\[auth\]' "$out/stats.toml"; then
                  echo "stats config must not have an auth section" >&2
                  exit 1
                fi
                grep -Eq '^state_dir = "/var/lib/glue/meetings"$' "$out/meetings-supervisor.toml"
                grep -Eq '^public_listener = "unix:/run/glue/meetings-supervisor/public.sock"$' "$out/meetings-supervisor.toml"
                grep -Eq '^\[meetings\]$' "$out/meetings-supervisor.toml"

                grep -Fxq 'd /var/lib/glue 0755 root root -' "$out/tmpfiles.rules"
                grep -Fxq 'd /run/glue 0755 root root -' "$out/tmpfiles.rules"
                grep -Fxq 'd /var/lib/glue/hub 0750 glue-hub glue-hub -' "$out/tmpfiles.rules"
                grep -Fxq 'd /run/glue/hub 0750 glue-hub glue-hub -' "$out/tmpfiles.rules"
                grep -Fxq 'd /var/lib/glue/specs 0750 glue-specs glue-specs -' "$out/tmpfiles.rules"
                grep -Fxq 'd /run/glue/specs 0750 glue-specs glue-specs -' "$out/tmpfiles.rules"
              '';
        in
        {
          glue = glue;
          module-eval = moduleEval;
        }
      );

      formatter = forAllSystems (system: pkgs: pkgs.nixfmt);

      nixosModules.default = import ./nix/module.nix { inherit self; };
    };
}
