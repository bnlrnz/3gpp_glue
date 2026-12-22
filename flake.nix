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
          boolText = value: if value then "true" else "false";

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
                    ftpServer = "ftp.example.test";
                    ftpPort = 2121;
                    basePath = "/tsg_sa/WG3_Security/Custom";
                    syncPath = "/Meetings_3GPP_SYNC/SA3_Custom";
                    myCompany = "Example Corp";
                    timeoutSecs = 45;
                  };
                  meetingsSupervisor = {
                    enable = true;
                    auth.operatorTokenFile = "/run/secrets/glue-supervisor-token";
                  };
                };
              }
            ];
          };
          evalFetchSystem = lib.nixosSystem {
            system = system;
            modules = [
              self.nixosModules.default
              {
                system.stateVersion = "24.11";
                services.glue = {
                  enable = true;
                  stats = {
                    enable = true;
                    extraEnvironmentFile = "/run/secrets/glue-stats.env";
                    fetch.enable = true;
                  };
                };
              }
            ];
          };
          evalMirkoUrlSystem = lib.nixosSystem {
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
                    mirkoPublicUrl = "https://mirko.example.test/gateway";
                    peers.supervisor = "/run/glue/custom-supervisor.sock";
                  };
                  meetingsSupervisor = {
                    enable = true;
                    auth.operatorTokenFile = "/run/secrets/glue-supervisor-token";
                  };
                };
              }
            ];
          };
          evalInvalidMeetingsSystem = lib.nixosSystem {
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
                    mirkoPublicUrl = "ftp://mirko.example.test";
                  };
                  meetingsSupervisor = {
                    enable = true;
                    auth.operatorTokenFile = "/run/secrets/glue-supervisor-token";
                    trashDir = "relative/trash";
                    logsDir = "/var/lib/glue/../logs";
                    maxSessions = 0;
                    restartBackoffBaseSecs = 10;
                    restartBackoffMaxSecs = 5;
                    maxRestartAttempts = 0;
                    healthCheckIntervalSecs = 0;
                    mailScanIntervalSecs = 0;
                    gatewayMaxRequestBytes = 0;
                    mailScan.interval = "";
                    mailScan.randomizedDelaySec = "not-a-span";
                  };
                };
              }
            ];
          };
          evalInvalidSa3System = lib.nixosSystem {
            system = system;
            modules = [
              self.nixosModules.default
              {
                system.stateVersion = "24.11";
                services.glue = {
                  enable = true;
                  sa3 = {
                    enable = true;
                    auth.operatorTokenEnv = "GLUE_SA3_OPERATOR_TOKEN";
                    ftpServer = "ftp.example.org/path";
                    ftpPort = 0;
                    basePath = "relative/path";
                    syncPath = "/Meetings_3GPP_SYNC/../SA3";
                    myCompany = "   ";
                    timeoutSecs = 0;
                  };
                };
              }
            ];
          };
          evalConfig = evalSystem.config;
          etc = evalConfig.environment.etc;
          glueAssertions = evalConfig.services.glue._assertions;
          supervisorService = evalConfig.systemd.services.glue-meetings-supervisor;
          mailScanService = evalConfig.systemd.services.glue-meetings-mail-scan;
          mailScanTimer = evalConfig.systemd.timers.glue-meetings-mail-scan;
          mirkoUrlConfig = evalMirkoUrlSystem.config;
          mirkoUrlEtc = mirkoUrlConfig.environment.etc;
          mirkoUrlAssertions = mirkoUrlConfig.services.glue._assertions;
          fetchConfig = evalFetchSystem.config;
          fetchEtc = fetchConfig.environment.etc;
          fetchAssertions = fetchConfig.services.glue._assertions;
          fetchStatsService = fetchConfig.systemd.services.glue-stats;
          fetchService = fetchConfig.systemd.services.glue-stats-fetch;
          fetchTimer = fetchConfig.systemd.timers.glue-stats-fetch;
          invalidMeetingsAssertions = evalInvalidMeetingsSystem.config.services.glue._assertions;
          failedInvalidMeetingsAssertions = builtins.filter (
            assertion: !assertion.assertion
          ) invalidMeetingsAssertions;
          failedInvalidMeetingsMessages = lib.concatStringsSep "\n" (
            map (assertion: assertion.message) failedInvalidMeetingsAssertions
          );
          invalidSa3Assertions = evalInvalidSa3System.config.services.glue._assertions;
          failedInvalidSa3Assertions = builtins.filter (assertion: !assertion.assertion) invalidSa3Assertions;
          failedInvalidSa3Messages = lib.concatStringsSep "\n" (
            map (assertion: assertion.message) failedInvalidSa3Assertions
          );

          moduleEval =
            assert lib.assertMsg (lib.all (
              assertion: assertion.assertion
            ) glueAssertions) "services.glue assertions failed in the module-eval fixture";
            assert lib.assertMsg (lib.all (
              assertion: assertion.assertion
            ) fetchAssertions) "services.glue assertions failed in the stats-fetch module-eval fixture";
            assert lib.assertMsg (lib.all (
              assertion: assertion.assertion
            ) mirkoUrlAssertions) "services.glue assertions failed in the Mirko URL module-eval fixture";
            assert lib.assertMsg
              (
                builtins.length failedInvalidMeetingsAssertions == 11
                && lib.hasInfix "relative/trash" failedInvalidMeetingsMessages
                && lib.hasInfix "/var/lib/glue/../logs" failedInvalidMeetingsMessages
                && lib.hasInfix "services.glue.meetingsSupervisor.maxSessions" failedInvalidMeetingsMessages
                && lib.hasInfix "services.glue.meetingsSupervisor.restartBackoffMaxSecs" failedInvalidMeetingsMessages
                && lib.hasInfix "services.glue.meetingsSupervisor.maxRestartAttempts" failedInvalidMeetingsMessages
                && lib.hasInfix "services.glue.meetingsSupervisor.healthCheckIntervalSecs" failedInvalidMeetingsMessages
                && lib.hasInfix "services.glue.meetingsSupervisor.mailScanIntervalSecs" failedInvalidMeetingsMessages
                && lib.hasInfix "services.glue.meetingsSupervisor.gatewayMaxRequestBytes" failedInvalidMeetingsMessages
                && lib.hasInfix "services.glue.meetingsSupervisor.mailScan.interval" failedInvalidMeetingsMessages
                && lib.hasInfix "services.glue.meetingsSupervisor.mailScan.randomizedDelaySec" failedInvalidMeetingsMessages
                && lib.hasInfix "services.glue.hub.mirkoPublicUrl" failedInvalidMeetingsMessages
              )
              "invalid meetings supervisor settings must fail eleven module assertions: ${failedInvalidMeetingsMessages}";
            assert lib.assertMsg (
              builtins.length failedInvalidSa3Assertions == 6
              && lib.hasInfix "services.glue.sa3.ftpServer" failedInvalidSa3Messages
              && lib.hasInfix "services.glue.sa3.ftpPort" failedInvalidSa3Messages
              && lib.hasInfix "services.glue.sa3.basePath" failedInvalidSa3Messages
              && lib.hasInfix "services.glue.sa3.syncPath" failedInvalidSa3Messages
              && lib.hasInfix "services.glue.sa3.myCompany" failedInvalidSa3Messages
              && lib.hasInfix "services.glue.sa3.timeoutSecs" failedInvalidSa3Messages
            ) "invalid SA3 settings must fail the six SA3 module assertions: ${failedInvalidSa3Messages}";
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
                timerUnits = pkgs.writeText "glue-timer-units" (
                  lib.concatStringsSep "\n" (builtins.attrNames evalConfig.systemd.timers)
                );
                hubUser = evalConfig.systemd.services.glue-hub.serviceConfig.User;
                hubGroup = evalConfig.systemd.services.glue-hub.serviceConfig.Group;
                hubSupplementaryGroups = lib.concatStringsSep " " (
                  evalConfig.systemd.services.glue-hub.serviceConfig.SupplementaryGroups or [ ]
                );
                statsUser = evalConfig.systemd.services.glue-stats.serviceConfig.User;
                sa3User = evalConfig.systemd.services.glue-sa3.serviceConfig.User;
                sa3ReadWritePaths = lib.concatStringsSep " " (
                  evalConfig.systemd.services.glue-sa3.serviceConfig.ReadWritePaths
                );
                supervisorKillMode = supervisorService.serviceConfig.KillMode;
                supervisorRestart = supervisorService.serviceConfig.Restart;
                supervisorExecStart = builtins.unsafeDiscardStringContext supervisorService.serviceConfig.ExecStart;
                supervisorHasGluePath = if builtins.elem glue (supervisorService.path or [ ]) then "1" else "0";
                supervisorUser = supervisorService.serviceConfig.User;
                supervisorGroup = supervisorService.serviceConfig.Group;
                supervisorReadWritePaths = lib.concatStringsSep " " (
                  supervisorService.serviceConfig.ReadWritePaths
                );
                mailScanScript = mailScanService.serviceConfig.ExecStart;
                mailScanServiceUser = mailScanService.serviceConfig.User;
                mailScanServiceGroup = mailScanService.serviceConfig.Group;
                mailScanServiceType = mailScanService.serviceConfig.Type;
                mailScanServicePrivateTmp = boolText mailScanService.serviceConfig.PrivateTmp;
                mailScanServiceProtectHome = boolText mailScanService.serviceConfig.ProtectHome;
                mailScanServiceProtectSystem = mailScanService.serviceConfig.ProtectSystem;
                mailScanServiceNoNewPrivileges = boolText mailScanService.serviceConfig.NoNewPrivileges;
                mailScanServiceReadWritePaths = lib.concatStringsSep " " (
                  mailScanService.serviceConfig.ReadWritePaths
                );
                mailScanServiceEnvironment = lib.concatStringsSep " " (mailScanService.serviceConfig.Environment);
                mailScanServiceHasEnvironmentFile =
                  if mailScanService.serviceConfig ? EnvironmentFile then "1" else "0";
                mailScanTimerOnCalendar = mailScanTimer.timerConfig.OnCalendar;
                mailScanTimerPersistent = boolText mailScanTimer.timerConfig.Persistent;
                mailScanTimerRandomizedDelaySec = mailScanTimer.timerConfig.RandomizedDelaySec;
                mailScanTimerWantedBy = lib.concatStringsSep " " (mailScanTimer.wantedBy or [ ]);
                mirkoUrlHubConfig = mirkoUrlEtc."glue/hub.toml".source;

                fetchStatsConfig = fetchEtc."glue/stats.toml".source;
                fetchServiceUnits = pkgs.writeText "glue-stats-fetch-service-units" (
                  lib.concatStringsSep "\n" (builtins.attrNames fetchConfig.systemd.services)
                );
                fetchTimerUnits = pkgs.writeText "glue-stats-fetch-timer-units" (
                  lib.concatStringsSep "\n" (builtins.attrNames fetchConfig.systemd.timers)
                );
                fetchScript = fetchService.serviceConfig.ExecStart;
                fetchServiceUser = fetchService.serviceConfig.User;
                fetchServiceGroup = fetchService.serviceConfig.Group;
                fetchServiceType = fetchService.serviceConfig.Type;
                fetchServicePrivateTmp = boolText fetchService.serviceConfig.PrivateTmp;
                fetchServiceProtectHome = boolText fetchService.serviceConfig.ProtectHome;
                fetchServiceProtectSystem = fetchService.serviceConfig.ProtectSystem;
                fetchServiceNoNewPrivileges = boolText fetchService.serviceConfig.NoNewPrivileges;
                fetchServiceReadWritePaths = lib.concatStringsSep " " (fetchService.serviceConfig.ReadWritePaths);
                fetchServiceEnvironment = lib.concatStringsSep " " (fetchService.serviceConfig.Environment);
                fetchServiceHasEnvironmentFile = if fetchService.serviceConfig ? EnvironmentFile then "1" else "0";
                fetchStatsRoleEnvironmentFile = fetchStatsService.serviceConfig.EnvironmentFile or "";
                fetchTimerOnCalendar = fetchTimer.timerConfig.OnCalendar;
                fetchTimerPersistent = boolText fetchTimer.timerConfig.Persistent;
                fetchTimerRandomizedDelaySec = fetchTimer.timerConfig.RandomizedDelaySec;
                fetchTimerWantedBy = lib.concatStringsSep " " (fetchTimer.wantedBy or [ ]);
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
                cp "$timerUnits" "$out/timer-units"
                mkdir -p "$out/mail-scan" "$out/mirko-url"
                cp "$mailScanScript" "$out/mail-scan/script"
                cp "$mirkoUrlHubConfig" "$out/mirko-url/hub.toml"

                grep -Fxq 'glue-hub' "$out/service-units"
                grep -Fxq 'glue-specs' "$out/service-units"
                grep -Fxq 'glue-scas' "$out/service-units"
                grep -Fxq 'glue-stats' "$out/service-units"
                grep -Fxq 'glue-sa3' "$out/service-units"
                grep -Fxq 'glue-meetings-supervisor' "$out/service-units"
                grep -Fxq 'glue-meetings-mail-scan' "$out/service-units"
                grep -Fxq 'glue-meetings-mail-scan' "$out/timer-units"
                if grep -Fxq 'glue-hub-daily' "$out/service-units"; then
                  echo "daily service must be disabled by default" >&2
                  exit 1
                fi
                if grep -Fxq 'glue-stats-fetch' "$out/service-units"; then
                  echo "stats fetch service must be disabled by default" >&2
                  exit 1
                fi
                if grep -Fxq 'glue-stats-fetch' "$out/timer-units"; then
                  echo "stats fetch timer must be disabled by default" >&2
                  exit 1
                fi

                test "$hubUser" = "glue-hub"
                test "$hubGroup" = "glue-hub"
                test "$statsUser" = "glue-stats"
                test "$sa3User" = "glue-sa3"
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
                grep -Eq '^supervisor = "/run/glue/meetings-supervisor/internal.sock"$' "$out/hub.toml"
                if grep -Eq '^mirko_public_url' "$out/hub.toml"; then
                  echo "hub config must omit mirko_public_url by default" >&2
                  exit 1
                fi
                grep -Eq '^mirko_public_url = "https://mirko.example.test/gateway"$' "$out/mirko-url/hub.toml"
                grep -Eq '^supervisor = "/run/glue/custom-supervisor.sock"$' "$out/mirko-url/hub.toml"
                if grep -Eq '^supervisor = "/run/glue/meetings-supervisor/internal.sock"$' "$out/mirko-url/hub.toml"; then
                  echo "explicit hub.peers.supervisor override must be preserved" >&2
                  exit 1
                fi
                grep -Eq 'GLUE_SPECS_OPERATOR_TOKEN' "$out/specs.toml"
                grep -Eq '^public_listener = "127.0.0.1:18082"$' "$out/scas.toml"
                grep -Eq 'GLUE_SA3_OPERATOR_TOKEN' "$out/sa3.toml"
                grep -Eq '^role = "sa3"$' "$out/sa3.toml"
                grep -Eq '^state_dir = "/var/lib/glue/sa3"$' "$out/sa3.toml"
                grep -Eq '^public_listener = "unix:/run/glue/sa3/public.sock"$' "$out/sa3.toml"
                grep -Eq '^internal_listener = "/run/glue/sa3/internal.sock"$' "$out/sa3.toml"
                grep -Eq '^\[sa3\]$' "$out/sa3.toml"
                grep -Eq '^workbooks_dir = "/var/lib/glue/sa3/workbooks"$' "$out/sa3.toml"
                grep -Eq '^downloads_dir = "/var/lib/glue/sa3/downloads"$' "$out/sa3.toml"
                grep -Eq '^ftp_server = "ftp.example.test"$' "$out/sa3.toml"
                grep -Eq '^ftp_port = 2121$' "$out/sa3.toml"
                grep -Eq '^base_path = "/tsg_sa/WG3_Security/Custom"$' "$out/sa3.toml"
                grep -Eq '^sync_path = "/Meetings_3GPP_SYNC/SA3_Custom"$' "$out/sa3.toml"
                grep -Eq '^my_company = "Example Corp"$' "$out/sa3.toml"
                grep -Eq '^timeout_secs = 45$' "$out/sa3.toml"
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
                grep -Eq '^sessions_dir = "/var/lib/glue/meetings/sessions"$' "$out/meetings-supervisor.toml"
                grep -Eq '^mail_store_dir = "/var/lib/glue/meetings/mail"$' "$out/meetings-supervisor.toml"
                grep -Eq '^registry_path = "/var/lib/glue/meetings/registry.sqlite"$' "$out/meetings-supervisor.toml"
                grep -Eq '^trash_dir = "/var/lib/glue/meetings/trash"$' "$out/meetings-supervisor.toml"
                grep -Eq '^logs_dir = "/var/lib/glue/meetings/logs"$' "$out/meetings-supervisor.toml"
                grep -Eq '^locks_dir = "/var/lib/glue/meetings/locks"$' "$out/meetings-supervisor.toml"
                grep -Eq '^max_sessions = 32$' "$out/meetings-supervisor.toml"
                grep -Eq '^restart_backoff_base_secs = 2$' "$out/meetings-supervisor.toml"
                grep -Eq '^restart_backoff_max_secs = 300$' "$out/meetings-supervisor.toml"
                grep -Eq '^max_restart_attempts = 8$' "$out/meetings-supervisor.toml"
                grep -Eq '^health_check_interval_secs = 10$' "$out/meetings-supervisor.toml"
                grep -Eq '^mail_scan_interval_secs = 300$' "$out/meetings-supervisor.toml"
                grep -Eq '^gateway_max_request_bytes = 1048576$' "$out/meetings-supervisor.toml"
                if grep -Eq '^(session_id|session_slug|session_prefix|credential_hash|supervisor_socket|supervisor_mail_socket) =' "$out/meetings-supervisor.toml"; then
                  echo "meetings supervisor config must not define per-session runtime settings" >&2
                  exit 1
                fi

                test "$supervisorKillMode" = "process"
                test "$supervisorRestart" = "always"
                test "$supervisorUser" = "glue-meetings-supervisor"
                test "$supervisorGroup" = "glue-meetings-supervisor"
                test "$supervisorHasGluePath" = "1"
                case "$supervisorExecStart" in
                  */bin/glue\ -c\ /etc/glue/meetings-supervisor.toml\ serve\ --role\ meetings-supervisor) ;;
                  *)
                    echo "supervisor ExecStart must invoke the packaged glue binary with supervisor config" >&2
                    exit 1
                    ;;
                esac
                for path in /var/lib/glue/meetings /var/lib/glue/meetings/sessions /var/lib/glue/meetings/mail /var/lib/glue/meetings/trash /var/lib/glue/meetings/logs /var/lib/glue/meetings/locks /var/lib/glue/meetings/run /var/lib/glue/meetings/run/sessions /run/glue/meetings-supervisor; do
                  case " $supervisorReadWritePaths " in
                    *" $path "*) ;;
                    *)
                      echo "supervisor service cannot write $path: $supervisorReadWritePaths" >&2
                      exit 1
                      ;;
                  esac
                done

                grep -Fxq 'd /var/lib/glue 0755 root root -' "$out/tmpfiles.rules"
                grep -Fxq 'd /run/glue 0755 root root -' "$out/tmpfiles.rules"
                grep -Fxq 'd /var/lib/glue/hub 0750 glue-hub glue-hub -' "$out/tmpfiles.rules"
                grep -Fxq 'd /run/glue/hub 0750 glue-hub glue-hub -' "$out/tmpfiles.rules"
                grep -Fxq 'd /var/lib/glue/specs 0750 glue-specs glue-specs -' "$out/tmpfiles.rules"
                grep -Fxq 'd /run/glue/specs 0750 glue-specs glue-specs -' "$out/tmpfiles.rules"
                grep -Fxq 'd /var/lib/glue/sa3 0750 glue-sa3 glue-sa3 -' "$out/tmpfiles.rules"
                grep -Fxq 'd /var/lib/glue/sa3/workbooks 0750 glue-sa3 glue-sa3 -' "$out/tmpfiles.rules"
                grep -Fxq 'd /var/lib/glue/sa3/downloads 0750 glue-sa3 glue-sa3 -' "$out/tmpfiles.rules"
                grep -Fxq 'd /run/glue/sa3 0750 glue-sa3 glue-sa3 -' "$out/tmpfiles.rules"
                for dir in \
                  /var/lib/glue/meetings \
                  /var/lib/glue/meetings/sessions \
                  /var/lib/glue/meetings/mail \
                  /var/lib/glue/meetings/trash \
                  /var/lib/glue/meetings/logs \
                  /var/lib/glue/meetings/locks \
                  /var/lib/glue/meetings/run \
                  /var/lib/glue/meetings/run/sessions \
                  /run/glue/meetings-supervisor; do
                  grep -Fxq "d $dir 0750 glue-meetings-supervisor glue-meetings-supervisor -" "$out/tmpfiles.rules"
                done
                for path in /var/lib/glue/sa3 /var/lib/glue/sa3/workbooks /var/lib/glue/sa3/downloads /run/glue/sa3; do
                  case " $sa3ReadWritePaths " in
                    *" $path "*) ;;
                    *)
                      echo "sa3 service cannot write $path: $sa3ReadWritePaths" >&2
                      exit 1
                      ;;
                  esac
                done

                test "$mailScanServiceUser" = "glue-meetings-supervisor"
                test "$mailScanServiceGroup" = "glue-meetings-supervisor"
                test "$mailScanServiceType" = "oneshot"
                test "$mailScanServicePrivateTmp" = "true"
                test "$mailScanServiceProtectHome" = "true"
                test "$mailScanServiceProtectSystem" = "strict"
                test "$mailScanServiceNoNewPrivileges" = "true"
                test "$mailScanServiceHasEnvironmentFile" = "0"
                test "$mailScanServiceEnvironment" = "HOME=/var/lib/glue/meetings"
                for path in /run/glue/meetings-supervisor /var/lib/glue/meetings /var/lib/glue/meetings/trash /var/lib/glue/meetings/logs /var/lib/glue/meetings/locks /var/lib/glue/meetings/run/sessions; do
                  case " $mailScanServiceReadWritePaths " in
                    *" $path "*) ;;
                    *)
                      echo "mail scan service cannot access $path: $mailScanServiceReadWritePaths" >&2
                      exit 1
                      ;;
                  esac
                done
                test "$mailScanTimerOnCalendar" = "*:0/5"
                test "$mailScanTimerPersistent" = "true"
                test "$mailScanTimerRandomizedDelaySec" = "30s"
                case " $mailScanTimerWantedBy " in
                  *" timers.target "*) ;;
                  *)
                    echo "mail scan timer must be wanted by timers.target" >&2
                    exit 1
                    ;;
                esac

                grep -Fq 'set -euo pipefail' "$out/mail-scan/script"
                grep -Fq -- '--fail --silent --show-error' "$out/mail-scan/script"
                grep -Fq -- '--unix-socket' "$out/mail-scan/script"
                grep -Fq -- '/run/glue/meetings-supervisor/internal.sock' "$out/mail-scan/script"
                grep -Fq -- "-X POST -H 'Content-Type: application/json' -d '{}'" "$out/mail-scan/script"
                grep -Fq -- 'http://localhost/internal/v1/meetings/mail/scan' "$out/mail-scan/script"
                test "$(grep -Fc '/bin/curl' "$out/mail-scan/script")" = "1"
                for forbidden in /run/secrets /etc/glue systemctl sudo https:// 'glue meeting'; do
                  if grep -Fq -- "$forbidden" "$out/mail-scan/script"; then
                    echo "mail scan script must not reference $forbidden" >&2
                    exit 1
                  fi
                done

                mkdir -p "$out/stats-fetch"
                cp "$fetchStatsConfig" "$out/stats-fetch/stats.toml"
                cp "$fetchServiceUnits" "$out/stats-fetch/service-units"
                cp "$fetchTimerUnits" "$out/stats-fetch/timer-units"
                cp "$fetchScript" "$out/stats-fetch/script"

                grep -Fxq 'glue-stats' "$out/stats-fetch/service-units"
                grep -Fxq 'glue-stats-fetch' "$out/stats-fetch/service-units"
                grep -Fxq 'glue-stats-fetch' "$out/stats-fetch/timer-units"
                test "$fetchServiceUser" = "glue-stats"
                test "$fetchServiceGroup" = "glue-stats"
                test "$fetchServiceType" = "oneshot"
                test "$fetchServicePrivateTmp" = "true"
                test "$fetchServiceProtectHome" = "true"
                test "$fetchServiceProtectSystem" = "strict"
                test "$fetchServiceNoNewPrivileges" = "true"
                test "$fetchServiceHasEnvironmentFile" = "0"
                test "$fetchStatsRoleEnvironmentFile" = "/run/secrets/glue-stats.env"
                test "$fetchServiceEnvironment" = "HOME=/var/lib/glue/stats"
                case " $fetchServiceReadWritePaths " in
                  *" /run/glue/stats "*) ;;
                  *)
                    echo "stats fetch service cannot access the stats listener directory" >&2
                    exit 1
                    ;;
                esac
                test "$fetchTimerOnCalendar" = "Sun *-*-* 03:00:00"
                test "$fetchTimerPersistent" = "true"
                test "$fetchTimerRandomizedDelaySec" = "1h"
                case " $fetchTimerWantedBy " in
                  *" timers.target "*) ;;
                  *)
                    echo "stats fetch timer must be wanted by timers.target" >&2
                    exit 1
                    ;;
                esac

                grep -Eq '^role = "stats"$' "$out/stats-fetch/stats.toml"
                grep -Eq '^\[stats\]$' "$out/stats-fetch/stats.toml"
                if grep -Eq '^public_listener' "$out/stats-fetch/stats.toml"; then
                  echo "stats config must not have a public listener" >&2
                  exit 1
                fi
                if grep -Eq '^\[auth\]' "$out/stats-fetch/stats.toml"; then
                  echo "stats config must not have an auth section" >&2
                  exit 1
                fi

                grep -Fq 'set -euo pipefail' "$out/stats-fetch/script"
                grep -Fq -- '--fail --silent --show-error' "$out/stats-fetch/script"
                grep -Fq -- '--unix-socket' "$out/stats-fetch/script"
                grep -Fq -- "/run/glue/stats/internal.sock" "$out/stats-fetch/script"
                grep -Fq -- "-X POST -H 'Content-Type: application/json' -d '{}'" "$out/stats-fetch/script"
                meetings_line=$(grep -nF '/internal/v1/stats/fetch/meetings' "$out/stats-fetch/script" | cut -d: -f1 | head -n 1)
                participants_line=$(grep -nF '/internal/v1/stats/fetch/participants' "$out/stats-fetch/script" | cut -d: -f1 | head -n 1)
                ingest_line=$(grep -nF '/internal/v1/stats/ingest' "$out/stats-fetch/script" | cut -d: -f1 | head -n 1)
                test -n "$meetings_line"
                test -n "$participants_line"
                test -n "$ingest_line"
                test "$meetings_line" -lt "$participants_line"
                test "$participants_line" -lt "$ingest_line"
                for forbidden in GPPSTATS_USER GPPSTATS_PASSWORD /run/secrets systemctl sudo; do
                  if grep -Fq -- "$forbidden" "$out/stats-fetch/script"; then
                    echo "stats fetch script must not reference $forbidden" >&2
                    exit 1
                  fi
                done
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
