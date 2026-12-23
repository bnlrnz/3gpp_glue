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
                    scasPublicUrl = "/scas";
                    apps = [
                      {
                        name = "Spec Butler";
                        url = "https://butler.example.test";
                        description = "Search the 3GPP specification PDF archive";
                        category = "Specifications";
                        icon = "logos/spec-butler.svg";
                        healthUrl = "https://butler.example.test/healthz";
                        statusUrl = "/butler/api/status";
                      }
                      {
                        name = "Mirko";
                        url = "http://127.0.0.1:8000";
                      }
                    ];
                    watchlist = {
                      specs = [
                        "33.128"
                        "33128"
                      ];
                      scas = [ "33.511" ];
                      kinds = [
                        "spec_added"
                        "scas-update.v1"
                      ];
                    };
                    notify = {
                      enabled = true;
                      host = "mail.example.test";
                      port = 465;
                      starttls = false;
                      ssl = true;
                      username = "hub@example.test";
                      passwordFile = "/run/secrets/glue-smtp-password";
                      passwordEnv = "HUB_SMTP_PASSWORD";
                      sender = "3GPP Hub <hub@example.test>";
                      recipients = [
                        "ops@example.test"
                        "ben@example.test"
                      ];
                      subjectPrefix = "[3GPP Hub]";
                    };
                    jobs = {
                      scas_update = {
                        description = "Rebuild SCAS";
                        type = "scas";
                        schedule = "daily";
                        operation = "ais_report_update";
                        runEtsi = true;
                        latestOnly = false;
                        refreshVerzeichnisse = true;
                        timeout = 1800;
                      };
                      spec_metadata = {
                        description = "Refresh catalog";
                        type = "command";
                        schedule = "daily";
                        command = [
                          "/usr/bin/python3"
                          "/opt/script.py"
                          "--all"
                        ];
                        cwd = "/opt/butler";
                        env = {
                          PYTHONPATH = "/opt/lib";
                          LANG = "C.UTF-8";
                        };
                        timeout = 900;
                      };
                      specs_sync = {
                        type = "specs";
                        schedule = "daily";
                        documents = [ "33.128" ];
                        preferPdf = true;
                        dryRun = true;
                        timeout = 900;
                      };
                      specs_fetch = {
                        type = "specs";
                        schedule = "manual";
                        operation = "fetch";
                        documents = [
                          "33.328"
                          "33.511"
                        ];
                        purge = true;
                        preferPdf = false;
                        force = true;
                        dryRun = false;
                        timeout = 300;
                      };
                    };
                    actions = {
                      rebuild_scas = {
                        label = "Rebuild SCAS";
                        description = "Run the SCAS update job";
                        type = "job";
                        job = "scas_update";
                        confirm = true;
                        timeout = 1200;
                      };
                      run_script = {
                        label = "Run script";
                        description = "Run a fixed argv";
                        type = "command";
                        command = [
                          "/usr/bin/python3"
                          "/opt/script.py"
                        ];
                        cwd = "/opt/butler";
                        env = {
                          MODE = "full";
                        };
                        timeout = 300;
                      };
                      fetch_text = {
                        label = "Fetch text";
                        type = "http";
                        url = "https://butler.example.test/api/fetch";
                        method = "post";
                        body = "raw";
                        timeout = 60;
                        headers = {
                          "Content-Type" = "text/plain";
                        };
                      };
                      fetch_json = {
                        type = "http";
                        url = "http://127.0.0.1:9000/api";
                        json = {
                          documents = [
                            "33.128"
                            "33.328"
                          ];
                          limit = 2;
                        };
                        timeout = 60;
                      };
                    };
                    daily = {
                      enable = true;
                      interval = "*-*-* 04:30:00";
                      randomizedDelaySec = "15min";
                    };
                  };
                  specs = {
                    enable = true;
                    auth.operatorTokenEnv = "GLUE_SPECS_OPERATOR_TOKEN";
                    extraEnvironmentFile = "/run/secrets/glue-specs.env";
                    sync = {
                      enable = true;
                      interval = "Sun *-*-* 04:00:00";
                      randomizedDelaySec = "30min";
                      persistent = false;
                      releases = "g,h";
                      purge = false;
                      preferPdf = true;
                      force = true;
                      dryRun = true;
                      timeoutSecs = 120;
                      pollIntervalSecs = 2;
                    };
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
          evalSpecsSyncOffSystem = lib.nixosSystem {
            system = system;
            modules = [
              self.nixosModules.default
              {
                system.stateVersion = "24.11";
                services.glue = {
                  enable = true;
                  specs = {
                    enable = true;
                    auth.operatorTokenEnv = "GLUE_SPECS_OPERATOR_TOKEN";
                    extraEnvironmentFile = "/run/secrets/glue-specs.env";
                  };
                };
              }
            ];
          };
          evalSpecsSyncMinimalSystem = lib.nixosSystem {
            system = system;
            modules = [
              self.nixosModules.default
              {
                system.stateVersion = "24.11";
                services.glue = {
                  enable = true;
                  specs = {
                    enable = true;
                    auth.operatorTokenEnv = "GLUE_SPECS_OPERATOR_TOKEN";
                    extraEnvironmentFile = "/run/secrets/glue-specs.env";
                    extraEnvironment.SPEC_BUTLER_RELEASES = "f";
                    sync = {
                      enable = true;
                      releases = "a,b";
                    };
                  };
                };
              }
            ];
          };
          evalInvalidSpecsSyncSystem = lib.nixosSystem {
            system = system;
            modules = [
              self.nixosModules.default
              {
                system.stateVersion = "24.11";
                services.glue = {
                  enable = true;
                  specs.sync = {
                    enable = true;
                    interval = "";
                    randomizedDelaySec = "not-a-span";
                    releases = "g, h!";
                    timeoutSecs = 0;
                    pollIntervalSecs = 0;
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
          evalInvalidHubSystem = lib.nixosSystem {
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
                    daily = {
                      enable = true;
                      interval = "";
                      randomizedDelaySec = "not-a-span";
                    };
                    apps = [
                      {
                        name = " ";
                        url = "ftp://bad.example";
                        healthUrl = "/ok/../bad";
                        statusUrl = "relative/path";
                        icon = "/logos/a.svg";
                      }
                      {
                        name = "Spec Butler";
                        url = "https://ok.example";
                        icon = "logos/a b.svg";
                      }
                      {
                        name = "spec butler";
                        url = "https://ok.example";
                        icon = "logos/../a.svg";
                      }
                    ];
                    watchlist = {
                      specs = [
                        "33.128"
                        "33.128 bad"
                        "bad!"
                      ];
                      scas = [ "" ];
                      kinds = [
                        "spec_added"
                        "bad kind"
                        "bad!"
                      ];
                    };
                    notify = {
                      enabled = true;
                      host = "mail/example";
                      port = 0;
                      starttls = true;
                      ssl = true;
                      passwordFile = "relative/secret";
                      passwordEnv = "BAD-NAME";
                      sender = "bad\nsender";
                      recipients = [
                        "not-an-email"
                        "a@example\r\nBcc: x@example"
                      ];
                      subjectPrefix = "bad\nsubject";
                    };
                    jobs = {
                      scas_update = {
                        type = "scas";
                        command = [ "/bin/true" ];
                        cwd = "relative/work";
                        env = {
                          "A=B" = "value";
                          "" = "value";
                        };
                        documents = [ "33.128" ];
                        purge = true;
                        preferPdf = false;
                        force = true;
                        dryRun = false;
                        timeout = 0;
                      };
                      spec_metadata = {
                        type = "command";
                        command = [ ];
                        operation = "ais_report_update";
                        runEtsi = true;
                        latestOnly = false;
                        refreshVerzeichnisse = true;
                        timeout = 0;
                      };
                      command_specs_fields = {
                        type = "command";
                        command = [ "/bin/true" ];
                        operation = "sync";
                        documents = [ "33.128" ];
                        purge = true;
                        preferPdf = false;
                        force = true;
                        dryRun = false;
                      };
                      specs_bad = {
                        type = "specs";
                        command = [ "/bin/true" ];
                        operation = "ais_report_update";
                        runEtsi = true;
                        latestOnly = false;
                        refreshVerzeichnisse = true;
                        documents = [
                          ""
                          "bad doc"
                        ];
                      };
                      specs_fetch_missing_documents = {
                        type = "specs";
                        operation = "fetch";
                        documents = [ ];
                      };
                      "bad job!" = {
                        type = "command";
                        command = [ "/bin/true" ];
                      };
                    };
                    actions = {
                      rebuild_scas = {
                        type = "job";
                        job = "missing_job";
                        command = [ "/bin/true" ];
                        cwd = "relative/work";
                        env = {
                          "A=B" = "value";
                        };
                        url = "https://example.test";
                        body = "raw";
                        json = {
                          a = 1;
                        };
                        headers = {
                          "Bad Header" = "value";
                        };
                        timeout = 0;
                      };
                      run_script = {
                        type = "command";
                        command = [ "   " ];
                        job = "scas_update";
                        url = "https://example.test";
                        body = "raw";
                        json = {
                          a = 1;
                        };
                      };
                      fetch_text = {
                        type = "http";
                        url = "ftp://example.test";
                        method = "TRACE";
                        body = "raw";
                        json = {
                          a = 1;
                        };
                        command = [ "/bin/true" ];
                        headers = {
                          "X-Test" = "ok\r\nInjected: x";
                        };
                      };
                      "bad action!" = {
                        type = "command";
                        command = [ "/bin/true" ];
                      };
                    };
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
          specsSyncService = evalConfig.systemd.services.glue-specs-sync;
          specsSyncTimer = evalConfig.systemd.timers.glue-specs-sync;
          specsRoleService = evalConfig.systemd.services.glue-specs;
          specsSyncOffConfig = evalSpecsSyncOffSystem.config;
          specsSyncMinimalConfig = evalSpecsSyncMinimalSystem.config;
          invalidSpecsSyncAssertions = evalInvalidSpecsSyncSystem.config.services.glue._assertions;
          failedInvalidSpecsSyncAssertions = builtins.filter (
            assertion: !assertion.assertion
          ) invalidSpecsSyncAssertions;
          failedInvalidSpecsSyncMessages = lib.concatStringsSep "\n" (
            map (assertion: assertion.message) failedInvalidSpecsSyncAssertions
          );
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
          invalidHubAssertions = evalInvalidHubSystem.config.services.glue._assertions;
          failedInvalidHubAssertions = builtins.filter (assertion: !assertion.assertion) invalidHubAssertions;
          failedInvalidHubMessages = lib.concatStringsSep "\n" (
            map (assertion: assertion.message) failedInvalidHubAssertions
          );
          hubDailyService = evalConfig.systemd.services.glue-hub-daily;
          hubDailyTimer = evalConfig.systemd.timers.glue-hub-daily;

          moduleEval =
            assert lib.assertMsg (lib.all (
              assertion: assertion.assertion
            ) glueAssertions) "services.glue assertions failed in the module-eval fixture";
            assert lib.assertMsg (
              evalConfig.warnings == [ ]
            ) "module-eval fixture must not emit warnings (Hub daily placeholder warning must be gone)";
            assert lib.assertMsg (
              !(lib.any (warning: lib.hasInfix "SPEC_DOWNLOADER" warning) evalConfig.warnings)
            ) "valid Specs sync fixture with extraEnvironmentFile must not emit the SPEC_DOWNLOADER warning";
            assert lib.assertMsg (
              lib.all (assertion: assertion.assertion) specsSyncOffConfig.services.glue._assertions
              && !(specsSyncOffConfig.systemd.services ? glue-specs-sync)
              && !(specsSyncOffConfig.systemd.timers ? glue-specs-sync)
              && specsSyncOffConfig.warnings == [ ]
            ) "glue-specs-sync service/timer must be disabled unless services.glue.specs.sync.enable is true";
            assert lib.assertMsg (
              lib.all (assertion: assertion.assertion) specsSyncMinimalConfig.services.glue._assertions
              && specsSyncMinimalConfig.warnings == [ ]
              && specsSyncMinimalConfig.systemd.services ? glue-specs-sync
              && specsSyncMinimalConfig.systemd.timers ? glue-specs-sync
            ) "minimal Specs sync fixture must be valid without warnings";
            assert lib.assertMsg (
              builtins.length failedInvalidSpecsSyncAssertions == 6
              && lib.hasInfix "services.glue.specs.sync.enable requires services.glue.specs.enable" failedInvalidSpecsSyncMessages
              && lib.hasInfix "services.glue.specs.sync.interval" failedInvalidSpecsSyncMessages
              && lib.hasInfix "services.glue.specs.sync.randomizedDelaySec" failedInvalidSpecsSyncMessages
              && lib.hasInfix "services.glue.specs.sync.timeoutSecs" failedInvalidSpecsSyncMessages
              && lib.hasInfix "services.glue.specs.sync.pollIntervalSecs" failedInvalidSpecsSyncMessages
              && lib.hasInfix "services.glue.specs.sync.releases" failedInvalidSpecsSyncMessages
            ) "invalid Specs sync settings must fail six module assertions: ${failedInvalidSpecsSyncMessages}";
            assert lib.assertMsg (lib.any
              (
                warning:
                lib.hasInfix "enabled without SPEC_DOWNLOADER" warning
                && lib.hasInfix "sync endpoint returns no_downloader until configured" warning
              )
              evalInvalidSpecsSyncSystem.config.warnings
            ) "Specs sync enabled without SPEC_DOWNLOADER must emit a warning";
            assert lib.assertMsg (
              !(mirkoUrlConfig.systemd.services ? glue-hub-daily)
              && !(mirkoUrlConfig.systemd.timers ? glue-hub-daily)
            ) "glue-hub-daily service/timer must remain disabled unless services.glue.hub.daily.enable is true";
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
            assert lib.assertMsg (lib.all (needle: lib.hasInfix needle failedInvalidHubMessages) [
              "services.glue.hub.apps: each app name must not be empty."
              "services.glue.hub.apps: app names must be unique"
              "services.glue.hub.apps[].url"
              "services.glue.hub.apps[].healthUrl"
              "services.glue.hub.apps[].statusUrl"
              "services.glue.hub.apps[].icon"
              "services.glue.hub.watchlist.specs"
              "services.glue.hub.watchlist.scas"
              "services.glue.hub.watchlist.kinds"
              "services.glue.hub.notify.port"
              "services.glue.hub.notify.starttls and services.glue.hub.notify.ssl"
              "services.glue.hub.notify.host"
              "services.glue.hub.notify.sender"
              "services.glue.hub.notify.recipients"
              "services.glue.hub.notify.subjectPrefix"
              "services.glue.hub.notify.passwordFile"
              "services.glue.hub.notify.passwordEnv"
              "services.glue.hub.jobs: job names"
              "services.glue.hub.jobs.scas_update.command must be empty for scas jobs"
              "services.glue.hub.jobs.scas_update.timeout"
              "services.glue.hub.jobs.scas_update.cwd"
              "services.glue.hub.jobs.scas_update.env"
              "services.glue.hub.jobs.spec_metadata.command must be a non-empty"
              "services.glue.hub.jobs.spec_metadata.operation"
              "services.glue.hub.jobs.spec_metadata.run_etsi"
              "services.glue.hub.jobs.spec_metadata.latest_only"
              "services.glue.hub.jobs.spec_metadata.refresh_verzeichnisse"
              "services.glue.hub.jobs.scas_update.documents is only valid for specs jobs"
              "services.glue.hub.jobs.scas_update.purge is only valid for specs jobs"
              "services.glue.hub.jobs.scas_update.prefer_pdf is only valid for specs jobs"
              "services.glue.hub.jobs.scas_update.force is only valid for specs jobs"
              "services.glue.hub.jobs.scas_update.dry_run is only valid for specs jobs"
              "services.glue.hub.jobs.command_specs_fields.operation: specs operations are only valid for specs jobs"
              "services.glue.hub.jobs.command_specs_fields.documents is only valid for specs jobs"
              "services.glue.hub.jobs.command_specs_fields.purge is only valid for specs jobs"
              "services.glue.hub.jobs.command_specs_fields.prefer_pdf is only valid for specs jobs"
              "services.glue.hub.jobs.command_specs_fields.force is only valid for specs jobs"
              "services.glue.hub.jobs.command_specs_fields.dry_run is only valid for specs jobs"
              "services.glue.hub.jobs.specs_bad.command must be empty for specs jobs"
              "services.glue.hub.jobs.specs_bad.operation: SCAS operations are only valid for scas jobs"
              "services.glue.hub.jobs.specs_bad.run_etsi is only valid for scas jobs"
              "services.glue.hub.jobs.specs_bad.latest_only is only valid for scas jobs"
              "services.glue.hub.jobs.specs_bad.refresh_verzeichnisse is only valid for scas jobs"
              "services.glue.hub.jobs.specs_bad.documents entries must be non-empty and match"
              "services.glue.hub.jobs.specs_fetch_missing_documents.documents: specs fetch job requires at least one document"
              "services.glue.hub.actions: action names"
              "services.glue.hub.actions.rebuild_scas.job"
              "services.glue.hub.actions.rebuild_scas.timeout"
              "services.glue.hub.actions.rebuild_scas.cwd"
              "services.glue.hub.actions.rebuild_scas.env"
              "services.glue.hub.actions.rebuild_scas.headers"
              "services.glue.hub.actions.rebuild_scas.command"
              "services.glue.hub.actions.rebuild_scas.url"
              "services.glue.hub.actions.rebuild_scas.body"
              "services.glue.hub.actions.rebuild_scas.json"
              "services.glue.hub.actions.run_script.command"
              "services.glue.hub.actions.run_script.job"
              "services.glue.hub.actions.run_script.url"
              "services.glue.hub.actions.run_script.body"
              "services.glue.hub.actions.run_script.json"
              "services.glue.hub.actions.fetch_text.url"
              "services.glue.hub.actions.fetch_text.method"
              "services.glue.hub.actions.fetch_text.json"
              "services.glue.hub.actions.fetch_text.command"
              "services.glue.hub.actions.fetch_text.headers"
              "services.glue.hub.daily.interval"
              "services.glue.hub.daily.randomizedDelaySec"
            ]) "invalid Hub settings must fail the Hub module assertions: ${failedInvalidHubMessages}";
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
                hubWarnings = pkgs.writeText "glue-hub-warnings" (lib.concatStringsSep "\n" evalConfig.warnings);
                invalidHubMessages = pkgs.writeText "glue-invalid-hub-messages" failedInvalidHubMessages;
                hubDailyServiceType = hubDailyService.serviceConfig.Type;
                hubDailyServiceRestart = hubDailyService.serviceConfig.Restart;
                hubDailyServiceUser = hubDailyService.serviceConfig.User;
                hubDailyServiceGroup = hubDailyService.serviceConfig.Group;
                hubDailyServiceExecStart = builtins.unsafeDiscardStringContext hubDailyService.serviceConfig.ExecStart;
                hubDailyServicePrivateTmp = boolText hubDailyService.serviceConfig.PrivateTmp;
                hubDailyServiceProtectHome = boolText hubDailyService.serviceConfig.ProtectHome;
                hubDailyServiceProtectSystem = hubDailyService.serviceConfig.ProtectSystem;
                hubDailyServiceNoNewPrivileges = boolText hubDailyService.serviceConfig.NoNewPrivileges;
                hubDailyServiceReadWritePaths = lib.concatStringsSep " " (
                  hubDailyService.serviceConfig.ReadWritePaths
                );
                hubDailyServiceEnvironment = lib.concatStringsSep " " (hubDailyService.serviceConfig.Environment);
                hubDailyServiceWorkingDirectory = hubDailyService.serviceConfig.WorkingDirectory;
                hubDailySupplementaryGroups = lib.concatStringsSep " " (
                  hubDailyService.serviceConfig.SupplementaryGroups or [ ]
                );
                hubDailyTimerOnCalendar = hubDailyTimer.timerConfig.OnCalendar;
                hubDailyTimerPersistent = boolText hubDailyTimer.timerConfig.Persistent;
                hubDailyTimerRandomizedDelaySec = hubDailyTimer.timerConfig.RandomizedDelaySec;
                hubDailyTimerWantedBy = lib.concatStringsSep " " (hubDailyTimer.wantedBy or [ ]);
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

                specsSyncScript = specsSyncService.serviceConfig.ExecStart;
                specsSyncServiceUser = specsSyncService.serviceConfig.User;
                specsSyncServiceGroup = specsSyncService.serviceConfig.Group;
                specsSyncServiceType = specsSyncService.serviceConfig.Type;
                specsSyncServiceRestart = specsSyncService.serviceConfig.Restart;
                specsSyncServiceTimeoutStartSec = specsSyncService.serviceConfig.TimeoutStartSec;
                specsSyncServiceEnvironment = lib.concatStringsSep " " (specsSyncService.serviceConfig.Environment);
                specsSyncServiceEnvironmentFile = specsSyncService.serviceConfig.EnvironmentFile or "";
                specsSyncServiceReadWritePaths = lib.concatStringsSep " " (
                  specsSyncService.serviceConfig.ReadWritePaths
                );
                specsSyncServiceAfter = lib.concatStringsSep " " (specsSyncService.after or [ ]);
                specsSyncServiceWants = lib.concatStringsSep " " (specsSyncService.wants or [ ]);
                specsRoleEnvironment = lib.concatStringsSep " " (specsRoleService.serviceConfig.Environment);
                specsRoleEnvironmentFile = specsRoleService.serviceConfig.EnvironmentFile or "";
                specsSyncTimerOnCalendar = specsSyncTimer.timerConfig.OnCalendar;
                specsSyncTimerPersistent = boolText specsSyncTimer.timerConfig.Persistent;
                specsSyncTimerRandomizedDelaySec = specsSyncTimer.timerConfig.RandomizedDelaySec;
                specsSyncTimerWantedBy = lib.concatStringsSep " " (specsSyncTimer.wantedBy or [ ]);
                specsSyncOffHasService = if specsSyncOffConfig.systemd.services ? glue-specs-sync then "1" else "0";
                specsSyncOffHasTimer = if specsSyncOffConfig.systemd.timers ? glue-specs-sync then "1" else "0";
                specsSyncMinimalScript =
                  specsSyncMinimalConfig.systemd.services.glue-specs-sync.serviceConfig.ExecStart;
                specsSyncMinimalTimeoutStartSec =
                  specsSyncMinimalConfig.systemd.services.glue-specs-sync.serviceConfig.TimeoutStartSec;
                specsSyncMinimalEnvironment = lib.concatStringsSep " " (
                  specsSyncMinimalConfig.systemd.services.glue-specs-sync.serviceConfig.Environment
                );
                specsSyncMinimalTimerOnCalendar =
                  specsSyncMinimalConfig.systemd.timers.glue-specs-sync.timerConfig.OnCalendar;
                specsSyncMinimalTimerPersistent = boolText (
                  specsSyncMinimalConfig.systemd.timers.glue-specs-sync.timerConfig.Persistent
                );
                specsSyncMinimalTimerRandomizedDelaySec =
                  specsSyncMinimalConfig.systemd.timers.glue-specs-sync.timerConfig.RandomizedDelaySec;
                invalidSpecsSyncMessages = pkgs.writeText "glue-invalid-specs-sync-messages" failedInvalidSpecsSyncMessages;
                invalidSpecsSyncWarnings = pkgs.writeText "glue-invalid-specs-sync-warnings" (
                  lib.concatStringsSep "\n" evalInvalidSpecsSyncSystem.config.warnings
                );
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
                cp "$hubWarnings" "$out/hub-warnings"
                cp "$invalidHubMessages" "$out/invalid-hub-messages"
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
                grep -Fxq 'glue-hub-daily' "$out/service-units"
                grep -Fxq 'glue-hub-daily' "$out/timer-units"
                if grep -Eq 'Phase 0 placeholder|not implemented' "$out/hub-warnings"; then
                  echo "Hub daily timer must not emit the removed Phase 0 placeholder warning" >&2
                  exit 1
                fi
                if [ "$(wc -c < "$out/hub-warnings")" -ne 0 ]; then
                  echo "valid module-eval fixture must not emit warnings: $(cat "$out/hub-warnings")" >&2
                  exit 1
                fi
                for needle in \
                  'services.glue.hub.apps: each app name must not be empty.' \
                  'services.glue.hub.apps: app names must be unique' \
                  'services.glue.hub.apps[].url' \
                  'services.glue.hub.apps[].healthUrl' \
                  'services.glue.hub.apps[].statusUrl' \
                  'services.glue.hub.apps[].icon' \
                  'services.glue.hub.watchlist.specs' \
                  'services.glue.hub.watchlist.scas' \
                  'services.glue.hub.watchlist.kinds' \
                  'services.glue.hub.notify.port' \
                  'services.glue.hub.notify.starttls and services.glue.hub.notify.ssl' \
                  'services.glue.hub.notify.host' \
                  'services.glue.hub.notify.sender' \
                  'services.glue.hub.notify.recipients' \
                  'services.glue.hub.notify.subjectPrefix' \
                  'services.glue.hub.notify.passwordFile' \
                  'services.glue.hub.notify.passwordEnv' \
                  'services.glue.hub.jobs: job names' \
                  'services.glue.hub.jobs.scas_update.command must be empty for scas jobs' \
                  'services.glue.hub.jobs.scas_update.timeout' \
                  'services.glue.hub.jobs.scas_update.cwd' \
                  'services.glue.hub.jobs.scas_update.env' \
                  'services.glue.hub.jobs.spec_metadata.command must be a non-empty' \
                  'services.glue.hub.jobs.spec_metadata.operation' \
                  'services.glue.hub.jobs.spec_metadata.run_etsi' \
                  'services.glue.hub.jobs.spec_metadata.latest_only' \
                  'services.glue.hub.jobs.spec_metadata.refresh_verzeichnisse' \
                  'services.glue.hub.jobs.scas_update.documents is only valid for specs jobs' \
                  'services.glue.hub.jobs.scas_update.purge is only valid for specs jobs' \
                  'services.glue.hub.jobs.scas_update.prefer_pdf is only valid for specs jobs' \
                  'services.glue.hub.jobs.scas_update.force is only valid for specs jobs' \
                  'services.glue.hub.jobs.scas_update.dry_run is only valid for specs jobs' \
                  'services.glue.hub.jobs.command_specs_fields.operation: specs operations are only valid for specs jobs' \
                  'services.glue.hub.jobs.command_specs_fields.documents is only valid for specs jobs' \
                  'services.glue.hub.jobs.command_specs_fields.purge is only valid for specs jobs' \
                  'services.glue.hub.jobs.command_specs_fields.prefer_pdf is only valid for specs jobs' \
                  'services.glue.hub.jobs.command_specs_fields.force is only valid for specs jobs' \
                  'services.glue.hub.jobs.command_specs_fields.dry_run is only valid for specs jobs' \
                  'services.glue.hub.jobs.specs_bad.command must be empty for specs jobs' \
                  'services.glue.hub.jobs.specs_bad.operation: SCAS operations are only valid for scas jobs' \
                  'services.glue.hub.jobs.specs_bad.run_etsi is only valid for scas jobs' \
                  'services.glue.hub.jobs.specs_bad.latest_only is only valid for scas jobs' \
                  'services.glue.hub.jobs.specs_bad.refresh_verzeichnisse is only valid for scas jobs' \
                  'services.glue.hub.jobs.specs_bad.documents entries must be non-empty and match' \
                  'services.glue.hub.jobs.specs_fetch_missing_documents.documents: specs fetch job requires at least one document' \
                  'services.glue.hub.actions: action names' \
                  'services.glue.hub.actions.rebuild_scas.job' \
                  'services.glue.hub.actions.rebuild_scas.timeout' \
                  'services.glue.hub.actions.rebuild_scas.cwd' \
                  'services.glue.hub.actions.rebuild_scas.env' \
                  'services.glue.hub.actions.rebuild_scas.headers' \
                  'services.glue.hub.actions.rebuild_scas.command' \
                  'services.glue.hub.actions.rebuild_scas.url' \
                  'services.glue.hub.actions.rebuild_scas.body' \
                  'services.glue.hub.actions.rebuild_scas.json' \
                  'services.glue.hub.actions.run_script.command' \
                  'services.glue.hub.actions.run_script.job' \
                  'services.glue.hub.actions.run_script.url' \
                  'services.glue.hub.actions.run_script.body' \
                  'services.glue.hub.actions.run_script.json' \
                  'services.glue.hub.actions.fetch_text.url' \
                  'services.glue.hub.actions.fetch_text.method' \
                  'services.glue.hub.actions.fetch_text.json' \
                  'services.glue.hub.actions.fetch_text.command' \
                  'services.glue.hub.actions.fetch_text.headers' \
                  'services.glue.hub.daily.interval' \
                  'services.glue.hub.daily.randomizedDelaySec'; do
                  if ! grep -Fq -- "$needle" "$out/invalid-hub-messages"; then
                    echo "invalid Hub fixture must fail assertion containing: $needle" >&2
                    cat "$out/invalid-hub-messages" >&2
                    exit 1
                  fi
                done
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
                grep -Eq '^\[hub\]$' "$out/hub.toml"
                grep -Eq '^scas_public_url = "/scas"$' "$out/hub.toml"
                grep -Eq '^\[\[hub\.apps\]\]$' "$out/hub.toml"
                test "$(grep -Fc '[[hub.apps]]' "$out/hub.toml")" = "2"
                grep -Fq 'name = "Spec Butler"' "$out/hub.toml"
                grep -Fq 'url = "https://butler.example.test"' "$out/hub.toml"
                grep -Fq 'description = "Search the 3GPP specification PDF archive"' "$out/hub.toml"
                grep -Fq 'category = "Specifications"' "$out/hub.toml"
                grep -Fq 'icon = "logos/spec-butler.svg"' "$out/hub.toml"
                grep -Fq 'health_url = "https://butler.example.test/healthz"' "$out/hub.toml"
                grep -Fq 'status_url = "/butler/api/status"' "$out/hub.toml"
                grep -Fq 'name = "Mirko"' "$out/hub.toml"
                grep -Fq 'url = "http://127.0.0.1:8000"' "$out/hub.toml"
                grep -Eq '^\[hub\.watchlist\]$' "$out/hub.toml"
                grep -Fq 'specs = ["33.128", "33128"]' "$out/hub.toml"
                grep -Fq 'scas = ["33.511"]' "$out/hub.toml"
                grep -Fq 'kinds = ["spec_added", "scas-update.v1"]' "$out/hub.toml"
                grep -Eq '^\[hub\.notify\]$' "$out/hub.toml"
                grep -Eq '^enabled = true$' "$out/hub.toml"
                grep -Eq '^host = "mail\.example\.test"$' "$out/hub.toml"
                grep -Eq '^port = 465$' "$out/hub.toml"
                grep -Eq '^starttls = false$' "$out/hub.toml"
                grep -Eq '^ssl = true$' "$out/hub.toml"
                grep -Eq '^username = "hub@example\.test"$' "$out/hub.toml"
                grep -Eq '^password_file = "/run/secrets/glue-smtp-password"$' "$out/hub.toml"
                grep -Eq '^password_env = "HUB_SMTP_PASSWORD"$' "$out/hub.toml"
                if grep -Eq '^password =' "$out/hub.toml"; then
                  echo "hub notify config must never contain a literal password value" >&2
                  exit 1
                fi
                grep -Fq 'sender = "3GPP Hub <hub@example.test>"' "$out/hub.toml"
                grep -Fq 'recipients = ["ops@example.test", "ben@example.test"]' "$out/hub.toml"
                grep -Fq 'subject_prefix = "[3GPP Hub]"' "$out/hub.toml"
                grep -Eq '^\[hub\.jobs\.scas_update\]$' "$out/hub.toml"
                grep -Eq '^description = "Rebuild SCAS"$' "$out/hub.toml"
                grep -Eq '^type = "scas"$' "$out/hub.toml"
                grep -Eq '^schedule = "daily"$' "$out/hub.toml"
                grep -Eq '^operation = "ais_report_update"$' "$out/hub.toml"
                grep -Eq '^run_etsi = true$' "$out/hub.toml"
                grep -Eq '^latest_only = false$' "$out/hub.toml"
                grep -Eq '^refresh_verzeichnisse = true$' "$out/hub.toml"
                grep -Eq '^timeout = 1800$' "$out/hub.toml"
                grep -Eq '^\[hub\.jobs\.spec_metadata\]$' "$out/hub.toml"
                grep -Eq '^description = "Refresh catalog"$' "$out/hub.toml"
                grep -Fq 'command = ["/usr/bin/python3", "/opt/script.py", "--all"]' "$out/hub.toml"
                grep -Eq '^cwd = "/opt/butler"$' "$out/hub.toml"
                grep -Eq '^timeout = 900$' "$out/hub.toml"
                grep -Eq '^\[hub\.jobs\.spec_metadata\.env\]$' "$out/hub.toml"
                grep -Eq '^PYTHONPATH = "/opt/lib"$' "$out/hub.toml"
                grep -Eq '^LANG = "C\.UTF-8"$' "$out/hub.toml"
                grep -Eq '^\[hub\.jobs\.specs_sync\]$' "$out/hub.toml"
                grep -Fq 'documents = ["33.128"]' "$out/hub.toml"
                grep -Eq '^prefer_pdf = true$' "$out/hub.toml"
                grep -Eq '^dry_run = true$' "$out/hub.toml"
                grep -Eq '^timeout = 900$' "$out/hub.toml"
                grep -Eq '^\[hub\.jobs\.specs_fetch\]$' "$out/hub.toml"
                grep -Eq '^type = "specs"$' "$out/hub.toml"
                grep -Eq '^operation = "fetch"$' "$out/hub.toml"
                grep -Fq 'documents = ["33.328", "33.511"]' "$out/hub.toml"
                grep -Eq '^purge = true$' "$out/hub.toml"
                grep -Eq '^prefer_pdf = false$' "$out/hub.toml"
                grep -Eq '^force = true$' "$out/hub.toml"
                grep -Eq '^dry_run = false$' "$out/hub.toml"
                grep -Eq '^timeout = 300$' "$out/hub.toml"
                test "$(grep -Ec '^operation = ' "$out/hub.toml")" = "2"
                grep -Eq '^\[hub\.actions\.rebuild_scas\]$' "$out/hub.toml"
                grep -Eq '^label = "Rebuild SCAS"$' "$out/hub.toml"
                grep -Eq '^type = "job"$' "$out/hub.toml"
                grep -Eq '^job = "scas_update"$' "$out/hub.toml"
                grep -Eq '^confirm = true$' "$out/hub.toml"
                grep -Eq '^timeout = 1200$' "$out/hub.toml"
                grep -Eq '^\[hub\.actions\.run_script\]$' "$out/hub.toml"
                grep -Fq 'command = ["/usr/bin/python3", "/opt/script.py"]' "$out/hub.toml"
                grep -Eq '^\[hub\.actions\.run_script\.env\]$' "$out/hub.toml"
                grep -Eq '^MODE = "full"$' "$out/hub.toml"
                grep -Eq '^\[hub\.actions\.fetch_text\]$' "$out/hub.toml"
                grep -Eq '^url = "https://butler\.example\.test/api/fetch"$' "$out/hub.toml"
                grep -Eq '^method = "post"$' "$out/hub.toml"
                grep -Eq '^body = "raw"$' "$out/hub.toml"
                grep -Eq '^\[hub\.actions\.fetch_text\.headers\]$' "$out/hub.toml"
                grep -Fq 'Content-Type = "text/plain"' "$out/hub.toml"
                grep -Eq '^\[hub\.actions\.fetch_json\]$' "$out/hub.toml"
                grep -Eq '^url = "http://127\.0\.0\.1:9000/api"$' "$out/hub.toml"
                grep -Eq '^\[hub\.actions\.fetch_json\.json\]$' "$out/hub.toml"
                grep -Fq 'documents = ["33.128", "33.328"]' "$out/hub.toml"
                grep -Eq '^limit = 2$' "$out/hub.toml"
                grep -Eq '^\[hub\.peers\]$' "$out/hub.toml"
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
                if grep -Eq '^\[\[hub\.apps\]\]|^\[hub\.(watchlist|notify|jobs|actions)\]' "$out/mirko-url/hub.toml"; then
                  echo "minimal hub config must omit unconfigured apps/watchlist/notify/jobs/actions sections" >&2
                  exit 1
                fi
                test "$hubDailyServiceType" = "oneshot"
                test "$hubDailyServiceRestart" = "no"
                test "$hubDailyServiceUser" = "glue-hub"
                test "$hubDailyServiceGroup" = "glue-hub"
                test "$hubDailyServiceWorkingDirectory" = "/var/lib/glue/hub"
                case "$hubDailyServiceExecStart" in
                  */bin/glue\ -c\ /etc/glue/hub.toml\ daily) ;;
                  *)
                    echo "hub daily ExecStart must invoke the packaged glue binary with hub config" >&2
                    exit 1
                    ;;
                esac
                test "$hubDailyServicePrivateTmp" = "true"
                test "$hubDailyServiceProtectHome" = "true"
                test "$hubDailyServiceProtectSystem" = "strict"
                test "$hubDailyServiceNoNewPrivileges" = "true"
                test "$hubDailyServiceEnvironment" = "HOME=/var/lib/glue/hub"
                for path in /var/lib/glue/hub /run/glue/hub; do
                  case " $hubDailyServiceReadWritePaths " in
                    *" $path "*) ;;
                    *)
                      echo "hub daily service cannot write $path: $hubDailyServiceReadWritePaths" >&2
                      exit 1
                      ;;
                  esac
                done
                for group in glue-specs glue-scas glue-stats glue-sa3 glue-meetings-supervisor; do
                  case " $hubDailySupplementaryGroups " in
                    *" $group "*) ;;
                    *)
                      echo "hub daily service is missing supplementary group $group" >&2
                      exit 1
                      ;;
                  esac
                done
                test "$hubDailyTimerOnCalendar" = "*-*-* 04:30:00"
                test "$hubDailyTimerPersistent" = "true"
                test "$hubDailyTimerRandomizedDelaySec" = "15min"
                case " $hubDailyTimerWantedBy " in
                  *" timers.target "*) ;;
                  *)
                    echo "hub daily timer must be wanted by timers.target" >&2
                    exit 1
                    ;;
                esac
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

                mkdir -p "$out/specs-sync"
                cp "$specsSyncScript" "$out/specs-sync/script"
                cp "$invalidSpecsSyncMessages" "$out/specs-sync/invalid-messages"
                cp "$invalidSpecsSyncWarnings" "$out/specs-sync/invalid-warnings"
                mkdir -p "$out/specs-sync-minimal"
                cp "$specsSyncMinimalScript" "$out/specs-sync-minimal/script"

                grep -Fxq 'glue-specs-sync' "$out/service-units"
                grep -Fxq 'glue-specs-sync' "$out/timer-units"
                test "$specsSyncOffHasService" = "0"
                test "$specsSyncOffHasTimer" = "0"
                test "$specsSyncServiceUser" = "glue-specs"
                test "$specsSyncServiceGroup" = "glue-specs"
                test "$specsSyncServiceType" = "oneshot"
                test "$specsSyncServiceRestart" = "no"
                test "$specsSyncServiceTimeoutStartSec" = "180s"
                test "$specsSyncServiceEnvironmentFile" = "/run/secrets/glue-specs.env"
                case " $specsSyncServiceEnvironment " in
                  *" HOME=/var/lib/glue/specs "*) ;;
                  *)
                    echo "Specs sync service missing HOME: $specsSyncServiceEnvironment" >&2
                    exit 1
                    ;;
                esac
                case " $specsSyncServiceEnvironment " in
                  *" SPEC_BUTLER_RELEASES=g,h "*) ;;
                  *)
                    echo "Specs sync service missing SPEC_BUTLER_RELEASES=g,h: $specsSyncServiceEnvironment" >&2
                    exit 1
                    ;;
                esac
                case " $specsRoleEnvironment " in
                  *" HOME=/var/lib/glue/specs "*) ;;
                  *)
                    echo "Specs role service missing HOME: $specsRoleEnvironment" >&2
                    exit 1
                    ;;
                esac
                case " $specsRoleEnvironment " in
                  *" SPEC_BUTLER_RELEASES=g,h "*) ;;
                  *)
                    echo "Specs role service missing SPEC_BUTLER_RELEASES=g,h: $specsRoleEnvironment" >&2
                    exit 1
                    ;;
                esac
                test "$specsRoleEnvironmentFile" = "/run/secrets/glue-specs.env"
                for path in /var/lib/glue/specs /var/lib/glue/specs/archive /run/glue/specs; do
                  case " $specsSyncServiceReadWritePaths " in
                    *" $path "*) ;;
                    *)
                      echo "Specs sync service cannot access $path: $specsSyncServiceReadWritePaths" >&2
                      exit 1
                      ;;
                  esac
                done
                for dep in network-online.target glue-specs.service; do
                  case " $specsSyncServiceAfter " in
                    *" $dep "*) ;;
                    *)
                      echo "Specs sync service must be after $dep: $specsSyncServiceAfter" >&2
                      exit 1
                      ;;
                  esac
                  case " $specsSyncServiceWants " in
                    *" $dep "*) ;;
                    *)
                      echo "Specs sync service must want $dep: $specsSyncServiceWants" >&2
                      exit 1
                      ;;
                  esac
                done
                test "$specsSyncTimerOnCalendar" = "Sun *-*-* 04:00:00"
                test "$specsSyncTimerPersistent" = "false"
                test "$specsSyncTimerRandomizedDelaySec" = "30min"
                case " $specsSyncTimerWantedBy " in
                  *" timers.target "*) ;;
                  *)
                    echo "Specs sync timer must be wanted by timers.target" >&2
                    exit 1
                    ;;
                esac

                grep -Fq 'set -euo pipefail' "$out/specs-sync/script"
                grep -Fq -- '--fail --silent --show-error' "$out/specs-sync/script"
                grep -Fq -- '--unix-socket' "$out/specs-sync/script"
                grep -Fq -- "/run/glue/specs/internal.sock" "$out/specs-sync/script"
                grep -Fq -- "-X POST -H 'Content-Type: application/json'" "$out/specs-sync/script"
                grep -Fq -- '{"dry_run":true,"force":true,"prefer_pdf":true,"purge":false}' "$out/specs-sync/script"
                grep -Fq -- 'http://localhost/internal/v1/specs/sync' "$out/specs-sync/script"
                grep -Fq -- 'http://localhost/internal/v1/specs/operations/$operation_id' "$out/specs-sync/script"
                grep -Fq -- '.operation.id' "$out/specs-sync/script"
                grep -Fq -- 'while [ "$attempt" -lt 60 ]' "$out/specs-sync/script"
                grep -Fq -- '/bin/sleep 2' "$out/specs-sync/script"
                grep -Fq -- 'failed|interrupted|cancelled' "$out/specs-sync/script"
                grep -Fq -- 'timed out after' "$out/specs-sync/script"
                grep -Fq -- '/bin/jq' "$out/specs-sync/script"
                test "$(grep -Fc '/bin/curl' "$out/specs-sync/script")" = "2"
                for forbidden in /run/secrets /etc/glue systemctl sudo https:// public.sock GLUE_SPECS_OPERATOR_TOKEN SPEC_DOWNLOADER; do
                  if grep -Fq -- "$forbidden" "$out/specs-sync/script"; then
                    echo "Specs sync script must not reference $forbidden" >&2
                    exit 1
                  fi
                done
                for needle in                   'services.glue.specs.sync.enable requires services.glue.specs.enable.'                   'services.glue.specs.sync.interval'                   'services.glue.specs.sync.randomizedDelaySec'                   'services.glue.specs.sync.timeoutSecs'                   'services.glue.specs.sync.pollIntervalSecs'                   'services.glue.specs.sync.releases'; do
                  if ! grep -Fq -- "$needle" "$out/specs-sync/invalid-messages"; then
                    echo "invalid Specs sync fixture must fail assertion containing: $needle" >&2
                    cat "$out/specs-sync/invalid-messages" >&2
                    exit 1
                  fi
                done
                grep -Fq -- 'enabled without SPEC_DOWNLOADER' "$out/specs-sync/invalid-warnings"
                grep -Fq -- 'sync endpoint returns no_downloader until configured' "$out/specs-sync/invalid-warnings"

                test "$specsSyncMinimalTimeoutStartSec" = "3660s"
                test "$specsSyncMinimalTimerOnCalendar" = "Sun *-*-* 03:00:00"
                test "$specsSyncMinimalTimerPersistent" = "true"
                test "$specsSyncMinimalTimerRandomizedDelaySec" = "1h"
                case " $specsSyncMinimalEnvironment " in
                  *" SPEC_BUTLER_RELEASES=a,b "*) ;;
                  *)
                    echo "Specs sync releases must take precedence over extraEnvironment: $specsSyncMinimalEnvironment" >&2
                    exit 1
                    ;;
                esac
                if printf '%s' "$specsSyncMinimalEnvironment" | grep -Fq -- 'SPEC_BUTLER_RELEASES=f'; then
                  echo "Specs sync releases must override extraEnvironment.SPEC_BUTLER_RELEASES: $specsSyncMinimalEnvironment" >&2
                  exit 1
                fi
                grep -Fq -- "-d '{}'" "$out/specs-sync-minimal/script"
                grep -Fq -- 'while [ "$attempt" -lt 720 ]' "$out/specs-sync-minimal/script"
                grep -Fq -- '/bin/sleep 5' "$out/specs-sync-minimal/script"
                for omitted in '"purge"' '"prefer_pdf"' '"force"' '"dry_run"'; do
                  if grep -Fq -- "$omitted" "$out/specs-sync-minimal/script"; then
                    echo "default Specs sync payload must omit unset flag $omitted" >&2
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
