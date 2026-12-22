# NixOS module for the Glue multi-role service stack.
#
# One module owns the per-role OS users/groups, state and runtime directories,
# minimal generated role TOML configs and per-role systemd services. Secrets
# stay outside the Nix store: generated configs only reference a runtime file
# or an environment variable supplied via EnvironmentFile. Caddy vhosts remain
# in the host configuration.
{ self }:
{
  config,
  lib,
  pkgs,
  ...
}:

let
  cfg = config.services.glue;
  tomlFormat = pkgs.formats.toml { };

  isSafeAbsolutePath =
    path: lib.isString path && lib.hasPrefix "/" path && !(lib.elem ".." (lib.splitString "/" path));

  listenerUnixPath =
    value:
    if value == null then
      null
    else if lib.hasPrefix "unix:" value then
      lib.removePrefix "unix:" value
    else if lib.hasPrefix "/" value then
      value
    else
      null;

  isLoopbackTcpListener =
    value:
    let
      prefixes = [
        "127.0.0.1:"
        "localhost:"
        "[::1]:"
      ];
      matched = lib.findFirst (prefix: lib.hasPrefix prefix value) null prefixes;
      port = if matched == null then "" else lib.removePrefix matched value;
    in
    matched != null && port != "" && builtins.match "[0-9]+" port != null;

  listenerValid =
    value:
    value == null
    || (
      let
        path = listenerUnixPath value;
      in
      (path != null && isSafeAbsolutePath path) || isLoopbackTcpListener value
    );

  isNonEmptySingleLine =
    value:
    lib.isString value
    && lib.strings.trim value != ""
    && builtins.match "[^\r\n\t]+" value != null;

  isSa3Host =
    value:
    lib.isString value
    && value != ""
    && builtins.match ".*[[:space:][:cntrl:]/\\\\].*" value == null;

  isSa3RemotePath =
    value:
    lib.isString value
    && value != ""
    && lib.hasPrefix "/" value
    && builtins.match ".*[[:space:][:cntrl:]].*" value == null
    && !(lib.elem ".." (lib.splitString "/" value));

  isSystemdTimeSpan =
    value:
    lib.isString value
    && builtins.match
      "[0-9]+(\\.[0-9]+)?(ns|us|ms|s|sec|m|min|h|hr|d|w|week)?( [0-9]+(\\.[0-9]+)?(ns|us|ms|s|sec|m|min|h|hr|d|w|week)?)*"
      (lib.strings.trim value)
      != null;

  isUnique = xs: lib.length (lib.unique xs) == lib.length xs;

  mkAuthOptions = {
    operatorTokenFile = lib.mkOption {
      type = lib.types.nullOr lib.types.str;
      default = null;
      description = ''
        Absolute path to a file containing the operator credential. The file is
        read at runtime and must not be placed in the Nix store. Mutually
        exclusive with `operatorTokenEnv`.
      '';
    };
    operatorTokenEnv = lib.mkOption {
      type = lib.types.nullOr lib.types.str;
      default = null;
      description = ''
        Environment variable name holding the operator credential. Supply its
        value through `extraEnvironmentFile` (for example a sops-rendered
        environment file). Mutually exclusive with `operatorTokenFile`.
      '';
    };
    secureCookie = lib.mkOption {
      type = lib.types.bool;
      default = true;
      description = "Mark the operator session cookie as `Secure` (keep true behind TLS).";
    };
    cookieName = lib.mkOption {
      type = lib.types.str;
      default = "glue_session";
      description = "Operator session cookie name.";
    };
  };

  mkPathOption =
    description: default:
    lib.mkOption {
      type = lib.types.str;
      inherit default description;
    };

  mkCommonRoleOptions =
    { role, publicDefault }:
    {
      enable = lib.mkOption {
        type = lib.types.bool;
        default = false;
        description = "Enable the Glue `${role}` role process.";
      };
      user = lib.mkOption {
        type = lib.types.str;
        default = "glue-${role}";
        description = "System user that runs the `${role}` role.";
      };
      group = lib.mkOption {
        type = lib.types.str;
        default = "glue-${role}";
        description = "System group that owns the `${role}` role state and sockets.";
      };
      publicListener = lib.mkOption {
        type = lib.types.nullOr lib.types.str;
        default = publicDefault;
        description = ''
          Public listener address: `unix:/absolute/path.sock`, an absolute Unix
          socket path, or a loopback `host:port` address. The default is a Unix
          socket under `/run/glue/<role>/`; grant Caddy access to that socket
          directory from the host configuration or override this with a
          loopback TCP address. Internal-only roles must keep this `null`.
        '';
      };
      internalListener = lib.mkOption {
        type = lib.types.str;
        default = "${config.services.glue.runtimeDir}/${role}/internal.sock";
        description = "Absolute Unix socket path for the role's internal listener.";
      };
      extraEnvironment = lib.mkOption {
        type = lib.types.attrsOf lib.types.str;
        default = { };
        description = "Additional non-secret environment variables for the role service.";
      };
      extraEnvironmentFile = lib.mkOption {
        type = lib.types.nullOr lib.types.str;
        default = null;
        description = ''
          Optional absolute path to a systemd environment file read at runtime
          (for example a sops-rendered file supplying the operator token
          variable). The file is not copied into the Nix store by this module.
        '';
      };
      extraReadWritePaths = lib.mkOption {
        type = lib.types.listOf lib.types.str;
        default = [ ];
        description = "Additional absolute paths writable by the role service.";
      };
    };

  roleOptions = {
    hub =
      mkCommonRoleOptions {
        role = "hub";
        publicDefault = "unix:${config.services.glue.runtimeDir}/hub/public.sock";
      }
      // {
        auth = mkAuthOptions;
        meetingWindows = lib.mkOption {
          type = lib.types.listOf (
            lib.types.submodule {
              options = {
                label = lib.mkOption {
                  type = lib.types.str;
                  description = "Non-empty label shown in the Hub overview.";
                };
                start = lib.mkOption {
                  type = lib.types.str;
                  description = "Inclusive ISO date or datetime when the window opens.";
                };
                end = lib.mkOption {
                  type = lib.types.str;
                  description = "Inclusive ISO date or datetime when the window closes.";
                };
                endDayInclusive = lib.mkOption {
                  type = lib.types.bool;
                  default = true;
                  description = "Whether an end date covers the whole end calendar day.";
                };
              };
            }
          );
          default = [ ];
          description = "Optional meeting windows shown on the Hub overview.";
        };
        peers = lib.mkOption {
          type = lib.types.attrsOf lib.types.str;
          default = { };
          description = ''
            Optional Hub event-aggregation peers: source name -> absolute
            internal Unix socket path (for example
            `specs = "/run/glue/specs/internal.sock"`).
          '';
        };
        daily = {
          enable = lib.mkOption {
            type = lib.types.bool;
            default = false;
            description = ''
              Enable the Hub daily systemd timer. Phase 0 placeholder: the
              `glue daily` subcommand is not implemented yet, so this default
              stays false until daily operations land.
            '';
          };
          interval = lib.mkOption {
            type = lib.types.str;
            default = "daily";
            description = "systemd `OnCalendar` expression for the Hub daily timer.";
          };
          randomizedDelaySec = lib.mkOption {
            type = lib.types.str;
            default = "1h";
            description = "Random delay added to the Hub daily timer run.";
          };
        };
      };

    specs =
      mkCommonRoleOptions {
        role = "specs";
        publicDefault = "unix:${config.services.glue.runtimeDir}/specs/public.sock";
      }
      // {
        auth = mkAuthOptions;
        archiveDir = mkPathOption "Specs PDF/DOC archive directory." (
          "${config.services.glue.stateDir}/specs/archive"
        );
        catalogPath = mkPathOption "Specs title catalog file." (
          "${config.services.glue.stateDir}/specs/catalog.json"
        );
      };

    scas =
      mkCommonRoleOptions {
        role = "scas";
        publicDefault = "unix:${config.services.glue.runtimeDir}/scas/public.sock";
      }
      // {
        auth = mkAuthOptions;
        archiveDir = mkPathOption "SCAS archive directory." (
          "${config.services.glue.stateDir}/scas/archive"
        );
        databasePath = mkPathOption "SCAS canonical database file." (
          "${config.services.glue.stateDir}/scas/scas.db"
        );
        reportsDir = mkPathOption "SCAS AIS/ETSI/NESAS reports directory." (
          "${config.services.glue.stateDir}/scas/reports"
        );
      };

    stats =
      mkCommonRoleOptions {
        role = "stats";
        publicDefault = null;
      }
      // {
        snapshotsDir = mkPathOption "Stats raw portal snapshots directory." (
          "${config.services.glue.stateDir}/stats/snapshots"
        );
        databasePath = mkPathOption "Stats canonical database file." (
          "${config.services.glue.stateDir}/stats/3gpp.sqlite"
        );
        artifactsDir = mkPathOption "Stats chart/report artifacts directory." (
          "${config.services.glue.stateDir}/stats/artifacts"
        );
        fetch = {
          enable = lib.mkOption {
            type = lib.types.bool;
            default = false;
            description = ''
              Enable the weekly Stats portal fetch timer. When enabled, a
              oneshot service calls the Stats internal API over its Unix socket
              (`fetch/meetings`, `fetch/participants`, then `ingest`). Defaults
              to false because portal credentials and network access are
              deployment concerns, and fetch operations fail closed without
              them.
            '';
          };
          interval = lib.mkOption {
            type = lib.types.str;
            default = "Sun *-*-* 03:00:00";
            description = "systemd `OnCalendar` expression for the Stats fetch timer.";
          };
          randomizedDelaySec = lib.mkOption {
            type = lib.types.str;
            default = "1h";
            description = "Random delay added to the Stats fetch timer run.";
          };
          persistent = lib.mkOption {
            type = lib.types.bool;
            default = true;
            description = "Run the Stats fetch timer after downtime if a trigger was missed.";
          };
        };
      };

    sa3 =
      mkCommonRoleOptions {
        role = "sa3";
        publicDefault = "unix:${config.services.glue.runtimeDir}/sa3/public.sock";
      }
      // {
        auth = mkAuthOptions;
        workbooksDir = mkPathOption "SA3 meeting-index workbooks directory." (
          "${config.services.glue.stateDir}/sa3/workbooks"
        );
        downloadsDir = mkPathOption "SA3 selected document downloads directory." (
          "${config.services.glue.stateDir}/sa3/downloads"
        );
        ftpServer = lib.mkOption {
          type = lib.types.str;
          default = "ftp.3gpp.org";
          description = ''
            SA3 archive FTP host name. Must be non-empty and must not contain
            whitespace, control characters or path separators.
          '';
        };
        ftpPort = lib.mkOption {
          type = lib.types.int;
          default = 21;
          description = "SA3 archive FTP port (1..65535).";
        };
        basePath = lib.mkOption {
          type = lib.types.str;
          default = "/tsg_sa/WG3_Security";
          description = ''
            SA3 remote meeting base path. Must start with `/` and must not
            contain whitespace, control characters or `..` segments.
          '';
        };
        syncPath = lib.mkOption {
          type = lib.types.str;
          default = "/Meetings_3GPP_SYNC/SA3";
          description = ''
            SA3 remote sync base path. Must start with `/` and must not contain
            whitespace, control characters or `..` segments.
          '';
        };
        myCompany = lib.mkOption {
          type = lib.types.str;
          default = "BSI";
          description = ''
            Company used for own/other SA3 contribution tables. Must not be
            empty or whitespace-only.
          '';
        };
        timeoutSecs = lib.mkOption {
          type = lib.types.int;
          default = 30;
          description = "SA3 archive network timeout in seconds (greater than zero).";
        };
      };

    meetingsSupervisor =
      mkCommonRoleOptions {
        role = "meetings-supervisor";
        publicDefault = "unix:${config.services.glue.runtimeDir}/meetings-supervisor/public.sock";
      }
      // {
        auth = mkAuthOptions;
        sessionsDir = mkPathOption "Meetings supervisor session folders directory." (
          "${config.services.glue.stateDir}/meetings/sessions"
        );
        mailStoreDir = mkPathOption "Meetings supervisor central mail store directory." (
          "${config.services.glue.stateDir}/meetings/mail"
        );
        registryPath = mkPathOption "Meetings supervisor session registry file." (
          "${config.services.glue.stateDir}/meetings/registry.sqlite"
        );
      };
  };

  roleEntries = [
    {
      key = "hub";
      role = "hub";
      cfg = cfg.hub;
      hasAuth = true;
      authRequired = true;
      publicRequired = true;
      publicAllowed = true;
      stateDir = "${cfg.stateDir}/hub";
    }
    {
      key = "specs";
      role = "specs";
      cfg = cfg.specs;
      hasAuth = true;
      authRequired = true;
      publicRequired = true;
      publicAllowed = true;
      stateDir = "${cfg.stateDir}/specs";
    }
    {
      key = "scas";
      role = "scas";
      cfg = cfg.scas;
      hasAuth = true;
      authRequired = true;
      publicRequired = true;
      publicAllowed = true;
      stateDir = "${cfg.stateDir}/scas";
    }
    {
      key = "stats";
      role = "stats";
      cfg = cfg.stats;
      hasAuth = false;
      authRequired = false;
      publicRequired = false;
      publicAllowed = false;
      stateDir = "${cfg.stateDir}/stats";
    }
    {
      key = "sa3";
      role = "sa3";
      cfg = cfg.sa3;
      hasAuth = true;
      authRequired = true;
      publicRequired = true;
      publicAllowed = true;
      stateDir = "${cfg.stateDir}/sa3";
    }
    {
      key = "meetingsSupervisor";
      role = "meetings-supervisor";
      cfg = cfg.meetingsSupervisor;
      hasAuth = true;
      authRequired = false;
      publicRequired = false;
      publicAllowed = true;
      stateDir = "${cfg.stateDir}/meetings";
    }
  ];

  enabledEntries = builtins.filter (entry: entry.cfg.enable) roleEntries;
  hubEntry = builtins.head (builtins.filter (entry: entry.key == "hub") roleEntries);
  statsEntry = builtins.head (builtins.filter (entry: entry.key == "stats") roleEntries);

  roleManagedPaths =
    entry:
    if entry.key == "specs" then
      [
        cfg.specs.archiveDir
        cfg.specs.catalogPath
      ]
    else if entry.key == "scas" then
      [
        cfg.scas.archiveDir
        cfg.scas.databasePath
        cfg.scas.reportsDir
      ]
    else if entry.key == "stats" then
      [
        cfg.stats.snapshotsDir
        cfg.stats.databasePath
        cfg.stats.artifactsDir
      ]
    else if entry.key == "sa3" then
      [
        cfg.sa3.workbooksDir
        cfg.sa3.downloadsDir
      ]
    else if entry.key == "meetingsSupervisor" then
      [
        cfg.meetingsSupervisor.sessionsDir
        cfg.meetingsSupervisor.mailStoreDir
        cfg.meetingsSupervisor.registryPath
      ]
    else
      [ ];

  roleDirectoryPaths =
    entry:
    if entry.key == "specs" then
      [ cfg.specs.archiveDir ]
    else if entry.key == "scas" then
      [
        cfg.scas.archiveDir
        cfg.scas.reportsDir
      ]
    else if entry.key == "stats" then
      [
        cfg.stats.snapshotsDir
        cfg.stats.artifactsDir
      ]
    else if entry.key == "sa3" then
      [
        cfg.sa3.workbooksDir
        cfg.sa3.downloadsDir
      ]
    else if entry.key == "meetingsSupervisor" then
      [
        cfg.meetingsSupervisor.sessionsDir
        cfg.meetingsSupervisor.mailStoreDir
      ]
    else
      [ ];

  roleFilePaths =
    entry:
    if entry.key == "specs" then
      [ cfg.specs.catalogPath ]
    else if entry.key == "scas" then
      [ cfg.scas.databasePath ]
    else if entry.key == "stats" then
      [ cfg.stats.databasePath ]
    else if entry.key == "meetingsSupervisor" then
      [ cfg.meetingsSupervisor.registryPath ]
    else
      [ ];

  roleStateDirs =
    entry:
    lib.unique (
      [ entry.stateDir ] ++ roleDirectoryPaths entry ++ map builtins.dirOf (roleFilePaths entry)
    );

  listenerUnixPaths =
    roleCfg:
    lib.optional (roleCfg.publicListener != null && listenerUnixPath roleCfg.publicListener != null) (
      listenerUnixPath roleCfg.publicListener
    )
    ++ lib.optional (listenerUnixPath roleCfg.internalListener != null) (
      listenerUnixPath roleCfg.internalListener
    );

  roleListenerDirs = roleCfg: lib.unique (map builtins.dirOf (listenerUnixPaths roleCfg));

  tokenReference =
    auth:
    if auth.operatorTokenFile != null then
      { file = auth.operatorTokenFile; }
    else if auth.operatorTokenEnv != null then
      { env = auth.operatorTokenEnv; }
    else
      null;

  authConfig =
    auth:
    let
      reference = tokenReference auth;
    in
    lib.optionalAttrs (reference != null) {
      auth = {
        operator_credential = reference;
        secure_cookie = auth.secureCookie;
        cookie_name = auth.cookieName;
      };
    };

  roleConfigData =
    entry:
    let
      roleCfg = entry.cfg;
    in
    {
      inherit (entry) role;
      state_dir = entry.stateDir;
      internal_listener = roleCfg.internalListener;
    }
    // lib.optionalAttrs (roleCfg.publicListener != null) {
      public_listener = roleCfg.publicListener;
    }
    // lib.optionalAttrs entry.hasAuth (authConfig roleCfg.auth)
    // (
      if entry.key == "hub" then
        lib.optionalAttrs (cfg.hub.meetingWindows != [ ] || cfg.hub.peers != { }) {
          hub =
            lib.optionalAttrs (cfg.hub.meetingWindows != [ ]) {
              meeting_windows = map (window: {
                inherit (window) label start end;
                end_day_inclusive = window.endDayInclusive;
              }) cfg.hub.meetingWindows;
            }
            // lib.optionalAttrs (cfg.hub.peers != { }) {
              peers = cfg.hub.peers;
            };
        }
      else if entry.key == "specs" then
        {
          specs = {
            archive_dir = cfg.specs.archiveDir;
            catalog_path = cfg.specs.catalogPath;
          };
        }
      else if entry.key == "scas" then
        {
          scas = {
            archive_dir = cfg.scas.archiveDir;
            database_path = cfg.scas.databasePath;
            reports_dir = cfg.scas.reportsDir;
          };
        }
      else if entry.key == "stats" then
        {
          stats = {
            snapshots_dir = cfg.stats.snapshotsDir;
            database_path = cfg.stats.databasePath;
            artifacts_dir = cfg.stats.artifactsDir;
          };
        }
      else if entry.key == "sa3" then
        {
          sa3 = {
            workbooks_dir = cfg.sa3.workbooksDir;
            downloads_dir = cfg.sa3.downloadsDir;
            ftp_server = cfg.sa3.ftpServer;
            ftp_port = cfg.sa3.ftpPort;
            base_path = cfg.sa3.basePath;
            sync_path = cfg.sa3.syncPath;
            my_company = cfg.sa3.myCompany;
            timeout_secs = cfg.sa3.timeoutSecs;
          };
        }
      else if entry.key == "meetingsSupervisor" then
        {
          meetings = {
            sessions_dir = cfg.meetingsSupervisor.sessionsDir;
            mail_store_dir = cfg.meetingsSupervisor.mailStoreDir;
            registry_path = cfg.meetingsSupervisor.registryPath;
          };
        }
      else
        { }
    );

  roleConfigs = lib.listToAttrs (
    map (entry: {
      name = entry.role;
      value = tomlFormat.generate "glue-${entry.role}.toml" (roleConfigData entry);
    }) roleEntries
  );

  pathAssertions =
    entry:
    let
      roleCfg = entry.cfg;
      base = "services.glue.${entry.key}";
      paths =
        roleManagedPaths entry
        ++ lib.optional (roleCfg.extraEnvironmentFile != null) roleCfg.extraEnvironmentFile
        ++ roleCfg.extraReadWritePaths
        ++ lib.optionals (entry.hasAuth && roleCfg.auth.operatorTokenFile != null) [
          roleCfg.auth.operatorTokenFile
        ];
      tokenCount =
        (if roleCfg.auth.operatorTokenFile != null then 1 else 0)
        + (if roleCfg.auth.operatorTokenEnv != null then 1 else 0);
      exactlyOneToken =
        (roleCfg.auth.operatorTokenFile != null && roleCfg.auth.operatorTokenEnv == null)
        || (roleCfg.auth.operatorTokenFile == null && roleCfg.auth.operatorTokenEnv != null);
      tokenEnv = roleCfg.auth.operatorTokenEnv;
    in
    map (path: {
      assertion = isSafeAbsolutePath path;
      message = "${base}: path `${path}` must be absolute and must not contain `..`.";
    }) paths
    ++ [
      {
        assertion = isSafeAbsolutePath roleCfg.internalListener;
        message = "${base}.internalListener must be an absolute Unix socket path.";
      }
      {
        assertion = listenerValid roleCfg.publicListener;
        message = "${base}.publicListener must be null, `unix:/absolute/path`, an absolute socket path, or a loopback `host:port` address.";
      }
      {
        assertion =
          listenerUnixPath roleCfg.publicListener == null
          || listenerUnixPath roleCfg.publicListener != roleCfg.internalListener;
        message = "${base}.publicListener must not use the same Unix socket as internalListener.";
      }
      {
        assertion = !entry.publicRequired || roleCfg.publicListener != null;
        message = "${base}.publicListener is required for the `${entry.role}` role.";
      }
      {
        assertion = entry.publicAllowed || roleCfg.publicListener == null;
        message = "${base}: role `${entry.role}` is internal-only and must not configure publicListener.";
      }
    ]
    ++ lib.optionals entry.hasAuth [
      {
        assertion = if entry.authRequired then exactlyOneToken else tokenCount <= 1;
        message =
          if entry.authRequired then
            "${base}.auth: set exactly one of operatorTokenFile or operatorTokenEnv for role `${entry.role}`."
          else
            "${base}.auth: set at most one of operatorTokenFile or operatorTokenEnv.";
      }
      {
        assertion =
          tokenEnv == null
          || (
            tokenEnv != ""
            && !(lib.hasInfix "=" tokenEnv)
            && !(lib.hasInfix " " tokenEnv)
            && !(lib.hasInfix "\n" tokenEnv)
            && !(lib.hasInfix "\t" tokenEnv)
            && !(lib.hasInfix "\r" tokenEnv)
          );
        message = "${base}.auth.operatorTokenEnv must be a valid environment variable name.";
      }
    ];

  moduleAssertions = [
    {
      assertion = isSafeAbsolutePath cfg.stateDir;
      message = "services.glue.stateDir must be absolute and must not contain `..`.";
    }
    {
      assertion = isSafeAbsolutePath cfg.runtimeDir;
      message = "services.glue.runtimeDir must be absolute and must not contain `..`.";
    }
    {
      assertion = isUnique (map (entry: entry.stateDir) enabledEntries);
      message = "services.glue: each enabled role must have a distinct state directory.";
    }
    {
      assertion = isUnique (map (entry: entry.cfg.user) enabledEntries);
      message = "services.glue: each enabled role must use a distinct OS user.";
    }
    {
      assertion = isUnique (map (entry: entry.cfg.group) enabledEntries);
      message = "services.glue: each enabled role must use a distinct OS group.";
    }
    {
      assertion = isUnique (lib.concatMap roleStateDirs enabledEntries);
      message = "services.glue: role state directories and role paths must not collide across roles.";
    }
    {
      assertion = isUnique (map (entry: entry.cfg.internalListener) enabledEntries);
      message = "services.glue: each enabled role must use a distinct internalListener socket.";
    }
    {
      assertion = !cfg.hub.daily.enable || cfg.hub.enable;
      message = "services.glue.hub.daily.enable requires services.glue.hub.enable.";
    }
    {
      assertion = !cfg.stats.fetch.enable || cfg.stats.enable;
      message = "services.glue.stats.fetch.enable requires services.glue.stats.enable.";
    }
    {
      assertion = isNonEmptySingleLine cfg.stats.fetch.interval;
      message = "services.glue.stats.fetch.interval must be a non-empty single-line systemd OnCalendar expression.";
    }
    {
      assertion = isSystemdTimeSpan cfg.stats.fetch.randomizedDelaySec;
      message = "services.glue.stats.fetch.randomizedDelaySec must be a systemd time span such as `1h` or `30min`.";
    }
    {
      assertion = !cfg.sa3.enable || isSa3Host cfg.sa3.ftpServer;
      message = "services.glue.sa3.ftpServer must be a non-empty host name without whitespace, control characters or path separators.";
    }
    {
      assertion = !cfg.sa3.enable || (cfg.sa3.ftpPort >= 1 && cfg.sa3.ftpPort <= 65535);
      message = "services.glue.sa3.ftpPort must be between 1 and 65535.";
    }
    {
      assertion = !cfg.sa3.enable || isSa3RemotePath cfg.sa3.basePath;
      message = "services.glue.sa3.basePath must start with `/` and must not contain whitespace, control characters or `..` segments.";
    }
    {
      assertion = !cfg.sa3.enable || isSa3RemotePath cfg.sa3.syncPath;
      message = "services.glue.sa3.syncPath must start with `/` and must not contain whitespace, control characters or `..` segments.";
    }
    {
      assertion = !cfg.sa3.enable || lib.strings.trim cfg.sa3.myCompany != "";
      message = "services.glue.sa3.myCompany must not be empty.";
    }
    {
      assertion = !cfg.sa3.enable || cfg.sa3.timeoutSecs > 0;
      message = "services.glue.sa3.timeoutSecs must be greater than zero.";
    }
    {
      assertion = lib.all (
        name:
        name != ""
        && lib.strings.toLower name != "hub"
        && builtins.match "[A-Za-z0-9_-]+" name != null
        && isSafeAbsolutePath cfg.hub.peers.${name}
      ) (builtins.attrNames cfg.hub.peers);
      message = "services.glue.hub.peers: names must be non-empty `[A-Za-z0-9_-]+` and not `hub`; paths must be absolute without `..`.";
    }
  ]
  ++ lib.concatMap pathAssertions enabledEntries;

  hardeningFor =
    entry:
    let
      roleCfg = entry.cfg;
      writablePaths = lib.unique (
        roleStateDirs entry ++ roleListenerDirs roleCfg ++ roleCfg.extraReadWritePaths
      );
      environment = [
        "HOME=${entry.stateDir}"
      ]
      ++ lib.mapAttrsToList (name: value: "${name}=${value}") roleCfg.extraEnvironment;
      supplementaryGroups =
        if entry.key == "hub" then
          lib.unique (
            map (other: other.cfg.group) (builtins.filter (other: other.key != "hub") enabledEntries)
          )
        else
          [ ];
    in
    {
      User = roleCfg.user;
      Group = roleCfg.group;
      WorkingDirectory = entry.stateDir;
      UMask = "0027";
      NoNewPrivileges = true;
      PrivateTmp = true;
      ProtectHome = true;
      ProtectSystem = "strict";
      ReadWritePaths = writablePaths;
      Environment = environment;
    }
    // lib.optionalAttrs (supplementaryGroups != [ ]) {
      SupplementaryGroups = supplementaryGroups;
    }
    // lib.optionalAttrs (roleCfg.extraEnvironmentFile != null) {
      EnvironmentFile = roleCfg.extraEnvironmentFile;
    };

  mkRoleService = entry: {
    description = "Glue ${entry.role} role";
    wantedBy = [ "multi-user.target" ];
    after = [ "network-online.target" ];
    wants = [ "network-online.target" ];
    serviceConfig = hardeningFor entry // {
      ExecStart = "${cfg.package}/bin/glue -c /etc/glue/${entry.role}.toml serve --role ${entry.role}";
      Restart = "always";
      RestartSec = 3;
    };
  };

  dailyService = lib.optionalAttrs (cfg.hub.enable && cfg.hub.daily.enable) {
    glue-hub-daily = {
      description = "Glue Hub daily operations (Phase 0 placeholder)";
      after = [ "network-online.target" ];
      wants = [ "network-online.target" ];
      serviceConfig = hardeningFor hubEntry // {
        Type = "oneshot";
        Restart = "no";
        ExecStart = "${cfg.package}/bin/glue -c /etc/glue/hub.toml daily";
      };
    };
  };

  dailyTimer = lib.optionalAttrs (cfg.hub.enable && cfg.hub.daily.enable) {
    glue-hub-daily = {
      description = "Glue Hub daily operations timer (Phase 0 placeholder)";
      wantedBy = [ "timers.target" ];
      timerConfig = {
        OnCalendar = cfg.hub.daily.interval;
        Persistent = true;
        RandomizedDelaySec = cfg.hub.daily.randomizedDelaySec;
      };
    };
  };

  statsFetchScript = pkgs.writeShellScript "glue-stats-fetch" ''
    set -euo pipefail
    ${pkgs.curl}/bin/curl --fail --silent --show-error --unix-socket ${lib.escapeShellArg cfg.stats.internalListener} -X POST -H 'Content-Type: application/json' -d '{}' http://localhost/internal/v1/stats/fetch/meetings
    ${pkgs.curl}/bin/curl --fail --silent --show-error --unix-socket ${lib.escapeShellArg cfg.stats.internalListener} -X POST -H 'Content-Type: application/json' -d '{}' http://localhost/internal/v1/stats/fetch/participants
    ${pkgs.curl}/bin/curl --fail --silent --show-error --unix-socket ${lib.escapeShellArg cfg.stats.internalListener} -X POST -H 'Content-Type: application/json' -d '{}' http://localhost/internal/v1/stats/ingest
  '';

  statsFetchServiceConfig =
    let
      hardening = lib.removeAttrs (hardeningFor statsEntry) [
        "Environment"
        "EnvironmentFile"
      ];
    in
    hardening
    // {
      Type = "oneshot";
      Restart = "no";
      Environment = [ "HOME=${statsEntry.stateDir}" ];
      ExecStart = "${statsFetchScript}";
    };

  statsFetchService = lib.optionalAttrs (cfg.stats.enable && cfg.stats.fetch.enable) {
    glue-stats-fetch = {
      description = "Glue Stats portal fetch and ingest";
      after = [ "glue-stats.service" ];
      wants = [ "glue-stats.service" ];
      serviceConfig = statsFetchServiceConfig;
    };
  };

  statsFetchTimer = lib.optionalAttrs (cfg.stats.enable && cfg.stats.fetch.enable) {
    glue-stats-fetch = {
      description = "Glue Stats portal fetch timer";
      wantedBy = [ "timers.target" ];
      timerConfig = {
        OnCalendar = cfg.stats.fetch.interval;
        Persistent = cfg.stats.fetch.persistent;
        RandomizedDelaySec = cfg.stats.fetch.randomizedDelaySec;
      };
    };
  };

  roleTmpfiles =
    entry:
    map (dir: "d ${dir} 0750 ${entry.cfg.user} ${entry.cfg.group} -") (
      lib.unique (roleStateDirs entry ++ roleListenerDirs entry.cfg)
    );
in
{
  options.services.glue = {
    enable = lib.mkEnableOption "the Glue multi-role service stack";

    package = lib.mkOption {
      type = lib.types.package;
      default = self.packages.${pkgs.stdenv.hostPlatform.system}.default;
      defaultText = lib.literalExpression "glue.packages.\${pkgs.stdenv.hostPlatform.system}.default";
      description = "The Glue package containing the `glue` executable.";
    };

    stateDir = lib.mkOption {
      type = lib.types.str;
      default = "/var/lib/glue";
      description = ''
        Base state directory. Role state lives in the SPEC §6 layout:
        `hub`, `specs`, `scas`, `stats`, `sa3` and `meetings`.
      '';
    };

    runtimeDir = lib.mkOption {
      type = lib.types.str;
      default = "/run/glue";
      description = "Base runtime directory for per-role public/internal Unix sockets.";
    };

    hub = roleOptions.hub;
    specs = roleOptions.specs;
    scas = roleOptions.scas;
    stats = roleOptions.stats;
    sa3 = roleOptions.sa3;
    meetingsSupervisor = roleOptions.meetingsSupervisor;

    _assertions = lib.mkOption {
      type = lib.types.listOf lib.types.anything;
      internal = true;
      readOnly = true;
      description = "Internal: evaluated Glue module assertions for lightweight checks.";
    };
  };

  config = lib.mkMerge [
    {
      services.glue._assertions = if cfg.enable then moduleAssertions else [ ];

      warnings =
        lib.optional (cfg.enable && cfg.hub.enable && cfg.hub.daily.enable)
          "services.glue.hub.daily: Phase 0 placeholder; the `glue daily` subcommand is not implemented yet and the timer will fail until it lands."
        ++
          lib.optional (
            cfg.enable
            && cfg.stats.enable
            && cfg.stats.fetch.enable
            && cfg.stats.extraEnvironmentFile == null
            && !(cfg.stats.extraEnvironment ? GPPSTATS_USER)
            && !(cfg.stats.extraEnvironment ? GPPSTATS_PASSWORD)
          )
            "services.glue.stats.fetch: enabled without Stats portal credentials in stats.extraEnvironmentFile (`GPPSTATS_USER`/`GPPSTATS_PASSWORD`); fetch operations fail closed until the Stats role environment supplies them."
        ++
          lib.optional (!cfg.enable && lib.any (entry: entry.cfg.enable) roleEntries)
            "services.glue: role options are enabled but services.glue.enable is false; no Glue services will be configured.";
    }
    (lib.mkIf cfg.enable {
      assertions = moduleAssertions;

      users.groups = lib.listToAttrs (
        map (entry: {
          name = entry.cfg.group;
          value = { };
        }) enabledEntries
      );

      users.users = lib.listToAttrs (
        map (entry: {
          name = entry.cfg.user;
          value = {
            isSystemUser = true;
            group = entry.cfg.group;
            home = entry.stateDir;
            description = "Glue ${entry.role} service user";
          };
        }) enabledEntries
      );

      systemd.tmpfiles.rules = lib.unique (
        [
          "d ${cfg.stateDir} 0755 root root -"
          "d ${cfg.runtimeDir} 0755 root root -"
        ]
        ++ lib.concatMap roleTmpfiles enabledEntries
      );

      environment.etc = lib.listToAttrs (
        map (entry: {
          name = "glue/${entry.role}.toml";
          value = {
            source = roleConfigs.${entry.role};
            mode = "0444";
          };
        }) enabledEntries
      );

      systemd.services =
        lib.listToAttrs (
          map (entry: {
            name = "glue-${entry.role}";
            value = mkRoleService entry;
          }) enabledEntries
        )
        // dailyService
        // statsFetchService;

      systemd.timers = dailyTimer // statsFetchTimer;
    })
  ];
}
