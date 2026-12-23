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

  # Supervisor runtime state/socket dirs. The supervisor state dir is fixed to
  # `<stateDir>/meetings` per SPEC §6; S7-08 derives per-session sockets and
  # generated runtime configs under `<state_dir>/run/sessions`.
  supervisorStateDir = "${cfg.stateDir}/meetings";
  supervisorRunDir = "${supervisorStateDir}/run";
  supervisorRunSessionsDir = "${supervisorRunDir}/sessions";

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
    lib.isString value && lib.strings.trim value != "" && builtins.match "[^\r\n\t]+" value != null;

  isSa3Host =
    value:
    lib.isString value && value != "" && builtins.match ".*[[:space:][:cntrl:]/\\\\].*" value == null;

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
    &&
      builtins.match "[0-9]+(\\.[0-9]+)?(ns|us|ms|s|sec|m|min|h|hr|d|w|week)?( [0-9]+(\\.[0-9]+)?(ns|us|ms|s|sec|m|min|h|hr|d|w|week)?)*" (
        lib.strings.trim value
      ) != null;

  isPublicUrl =
    value:
    let
      trimmed = lib.strings.trim value;
      badCharacters = builtins.match ".*[[:space:][:cntrl:]\\\\].*" trimmed != null;
      schemeParts = lib.splitString "://" trimmed;
      scheme = builtins.head schemeParts;
      rest = lib.concatStringsSep "://" (lib.tail schemeParts);
      authority = builtins.head (
        lib.splitString "/" (builtins.head (lib.splitString "?" (builtins.head (lib.splitString "#" rest))))
      );
    in
    lib.isString value
    && trimmed != ""
    && !badCharacters
    && (
      if lib.hasPrefix "/" trimmed then
        !(lib.hasPrefix "//" trimmed) && !(lib.elem ".." (lib.splitString "/" trimmed))
      else
        lib.length schemeParts >= 2
        && (lib.toLower scheme == "http" || lib.toLower scheme == "https")
        && authority != ""
    );

  isUnique = xs: lib.length (lib.unique xs) == lib.length xs;

  hasControlCharacter = value: builtins.match ".*[[:cntrl:]].*" value != null;

  hasWhitespaceOrControl = value: builtins.match ".*[[:space:][:cntrl:]].*" value != null;

  isSafeHubIcon =
    value:
    value == ""
    || (
      lib.isString value
      && !(hasWhitespaceOrControl value)
      && !(lib.hasInfix "\\" value)
      && !(lib.hasPrefix "/" value)
      && !(lib.elem ".." (lib.splitString "/" value))
      && builtins.stringLength value <= 128
    );

  isWatchlistSpecEntry = value: lib.isString value && builtins.match "[A-Za-z0-9.-]+" value != null;

  isSpecsDocument = value: lib.isString value && builtins.match "[A-Za-z0-9.-]+" value != null;

  isWatchlistKindEntry = value: lib.isString value && builtins.match "[A-Za-z0-9_.-]+" value != null;

  isValidSpecsReleaseList =
    value:
    lib.isString value && (value == "" || builtins.match "[A-Za-z0-9](,[A-Za-z0-9])*" value != null);

  isHubIdentifier =
    value:
    lib.isString value
    && builtins.stringLength value <= 64
    && builtins.match "[A-Za-z0-9_-]+" value != null;

  isEnvVarName = value: lib.isString value && builtins.match "[A-Za-z_][A-Za-z0-9_]*" value != null;

  # Nix strings cannot contain NUL bytes, so env names only need the `=` and
  # control-character checks; generated TOML cannot carry NUL values either.
  isValidEnvMap =
    env:
    lib.all (key: key != "" && !(lib.hasInfix "=" key) && !(hasControlCharacter key)) (
      builtins.attrNames env
    );

  isValidCommand =
    command:
    command != [ ]
    && lib.strings.trim (builtins.head command) != ""
    && lib.all (arg: lib.isString arg) command;

  isRuntimeSecretPath =
    value: isSafeAbsolutePath value && value != "/nix/store" && !(lib.hasPrefix "/nix/store/" value);

  isHttpToken =
    value:
    lib.isString value
    && value != ""
    && builtins.stringLength value <= 128
    && builtins.match "[A-Za-z0-9!#$%&'*+.^_`|~-]+" value != null;

  isValidHeaderMap =
    headers:
    lib.all (name: isHttpToken name && !(hasControlCharacter headers.${name})) (
      builtins.attrNames headers
    );

  isAbsoluteHttpUrl =
    value:
    let
      parts = lib.splitString "://" value;
      scheme = builtins.head parts;
      rest = lib.concatStringsSep "://" (lib.tail parts);
      authority = builtins.head (
        lib.splitString "/" (builtins.head (lib.splitString "?" (builtins.head (lib.splitString "#" rest))))
      );
    in
    lib.isString value
    && value != ""
    && !(hasWhitespaceOrControl value)
    && !(lib.hasInfix "\\" value)
    && lib.length parts >= 2
    && (lib.toLower scheme == "http" || lib.toLower scheme == "https")
    && authority != "";

  isHttpMethod =
    method:
    lib.elem (lib.toUpper method) [
      "GET"
      "POST"
      "PUT"
      "PATCH"
      "DELETE"
    ];

  isSafeHubHost =
    value:
    lib.isString value
    && lib.strings.trim value != ""
    && !(hasWhitespaceOrControl value)
    && !(lib.hasInfix "/" value)
    && !(lib.hasInfix "\\" value);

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
            `specs = "/run/glue/specs/internal.sock"`). When both the Hub and
            `meetingsSupervisor` are enabled, `supervisor` is auto-wired to
            the supervisor `internalListener` unless explicitly set here.
          '';
        };
        mirkoPublicUrl = lib.mkOption {
          type = lib.types.nullOr lib.types.str;
          default = null;
          description = ''
            Optional public base URL (or absolute path prefix) of the Mirko
            meetings supervisor gateway, generated as
            `hub.mirko_public_url` for Hub share links. Accepts an absolute
            `http://`/`https://` URL or an absolute path prefix starting with
            `/` (no whitespace, control characters, backslashes or `..`
            segments). Omitted by default.
          '';
        };
        scasPublicUrl = lib.mkOption {
          type = lib.types.nullOr lib.types.str;
          default = null;
          description = ''
            Optional public base URL (or absolute path prefix) of the SCAS
            Browser, generated as `hub.scas_public_url` for Hub AIS report
            links. Accepts an absolute `http://`/`https://` URL or an absolute
            path prefix starting with `/` (no whitespace, control characters,
            backslashes or `..` segments). Omitted by default.
          '';
        };
        apps = lib.mkOption {
          type = lib.types.listOf (
            lib.types.submodule {
              options = {
                name = lib.mkOption {
                  type = lib.types.str;
                  description = "Non-empty display name for the Hub tool card (unique, case-insensitively).";
                };
                url = lib.mkOption {
                  type = lib.types.str;
                  description = "Public URL or absolute path prefix for the Hub tool card.";
                };
                description = lib.mkOption {
                  type = lib.types.str;
                  default = "";
                  description = "Optional one-line description shown under the tool name.";
                };
                category = lib.mkOption {
                  type = lib.types.str;
                  default = "";
                  description = "Optional grouping label for the tools grid.";
                };
                icon = lib.mkOption {
                  type = lib.types.str;
                  default = "";
                  description = ''
                    Optional icon display path relative to the Hub static
                    assets (for example `logos/spec-butler.svg`). Must not
                    contain whitespace, control characters, backslashes, a
                    leading `/` or `..` segments, and must be at most 128
                    bytes.
                  '';
                };
                healthUrl = lib.mkOption {
                  type = lib.types.nullOr lib.types.str;
                  default = null;
                  description = "Optional health endpoint URL/path probed by the Hub health page.";
                };
                statusUrl = lib.mkOption {
                  type = lib.types.nullOr lib.types.str;
                  default = null;
                  description = "Optional status manifest URL/path for the Hub health page.";
                };
              };
            }
          );
          default = [ ];
          description = ''
            Linked tools shown on the Hub landing page and tools grid,
            generated as `[[hub.apps]]`. Entries must have non-empty unique
            names, valid public URLs and safe relative icon paths.
          '';
        };
        watchlist = lib.mkOption {
          type = lib.types.submodule {
            options = {
              specs = lib.mkOption {
                type = lib.types.listOf lib.types.str;
                default = [ ];
                description = "Spec identifiers (for example `33.128`) that trigger digest mail; empty means all.";
              };
              scas = lib.mkOption {
                type = lib.types.listOf lib.types.str;
                default = [ ];
                description = "SCAS identifiers (for example `33.511`) that trigger digest mail; empty means all.";
              };
              kinds = lib.mkOption {
                type = lib.types.listOf lib.types.str;
                default = [ ];
                description = "Event kinds (for example `spec_added`) that trigger digest mail; empty means all.";
              };
            };
          };
          default = { };
          description = ''
            Digest mail watchlist filters, generated as `[hub.watchlist]`
            when any list is non-empty. Entries must be non-empty ASCII
            identifiers without whitespace or control characters.
          '';
        };
        notify = lib.mkOption {
          type = lib.types.submodule {
            options = {
              enabled = lib.mkOption {
                type = lib.types.bool;
                default = false;
                description = "Send SMTP digest mail on watched changes, reports or failures.";
              };
              host = lib.mkOption {
                type = lib.types.str;
                default = "localhost";
                description = "SMTP host (non-empty, no whitespace/control characters or path separators).";
              };
              port = lib.mkOption {
                type = lib.types.int;
                default = 25;
                description = "SMTP port (1..65535).";
              };
              starttls = lib.mkOption {
                type = lib.types.bool;
                default = false;
                description = "Issue STARTTLS before sending; mutually exclusive with `ssl`.";
              };
              ssl = lib.mkOption {
                type = lib.types.bool;
                default = false;
                description = "Use implicit TLS; mutually exclusive with `starttls`.";
              };
              username = lib.mkOption {
                type = lib.types.str;
                default = "";
                description = "Optional SMTP username. The password is only ever a runtime file/env reference.";
              };
              passwordFile = lib.mkOption {
                type = lib.types.nullOr lib.types.str;
                default = null;
                description = ''
                  Absolute path to a runtime file containing the SMTP
                  password (for example a sops secret path). The file is read
                  at runtime and must never be placed in the Nix store.
                  Generated config references it as `hub.notify.password_file`.
                '';
              };
              passwordEnv = lib.mkOption {
                type = lib.types.nullOr lib.types.str;
                default = null;
                description = ''
                  Environment variable name holding the SMTP password,
                  matching `[A-Za-z_][A-Za-z0-9_]*`; supply its value at
                  runtime via `extraEnvironmentFile`. Generated config
                  references it as `hub.notify.password_env`. Defaults to
                  the runtime variable `HUB_SMTP_PASSWORD` when omitted.
                '';
              };
              sender = lib.mkOption {
                type = lib.types.str;
                default = "3gpp-hub@localhost";
                description = "Envelope From address; non-empty, single-line, no control characters.";
              };
              recipients = lib.mkOption {
                type = lib.types.listOf lib.types.str;
                default = [ ];
                description = "Mail recipients for new-document, report and failure notifications; entries contain `@` and no control characters.";
              };
              subjectPrefix = lib.mkOption {
                type = lib.types.str;
                default = "[3GPP Hub]";
                description = "Mail subject prefix; single-line without control characters.";
              };
            };
          };
          default = { };
          description = ''
            SMTP digest mail settings, generated as `[hub.notify]` when any
            setting differs from its default. Passwords are referenced only as
            runtime `passwordFile` or `passwordEnv` references; no literal
            secret value option exists.
          '';
        };
        jobs = lib.mkOption {
          type = lib.types.attrsOf (
            lib.types.submodule {
              options = {
                description = lib.mkOption {
                  type = lib.types.str;
                  default = "";
                  description = "Optional job description shown next to the job.";
                };
                type = lib.mkOption {
                  type = lib.types.enum [
                    "command"
                    "scas"
                    "specs"
                  ];
                  default = "command";
                  description = "Job implementation: fixed-argv `command`, typed SCAS operation, or typed Specs operation.";
                };
                schedule = lib.mkOption {
                  type = lib.types.enum [
                    "manual"
                    "daily"
                  ];
                  default = "manual";
                  description = "Whether the Hub daily timer runs this job.";
                };
                command = lib.mkOption {
                  type = lib.types.listOf lib.types.str;
                  default = [ ];
                  description = "Fixed argv for a command job (required non-empty); must be empty for scas and specs jobs.";
                };
                cwd = lib.mkOption {
                  type = lib.types.nullOr lib.types.str;
                  default = null;
                  description = "Optional absolute working directory for a command or scas job.";
                };
                env = lib.mkOption {
                  type = lib.types.attrsOf lib.types.str;
                  default = { };
                  description = "Extra environment for a job; names non-empty without `=` or control characters (values without NUL).";
                };
                timeout = lib.mkOption {
                  type = lib.types.int;
                  default = 3600;
                  description = "Seconds before the job is stopped (greater than zero).";
                };
                operation = lib.mkOption {
                  type = lib.types.nullOr (
                    lib.types.enum [
                      "update"
                      "ais_report_update"
                      "sync"
                      "fetch"
                    ]
                  );
                  default = null;
                  description = "Internal operation: `update`/`ais_report_update` for scas jobs, `sync`/`fetch` for specs jobs. Omitted keeps the type default (`update` for scas, `sync` for specs).";
                };
                runEtsi = lib.mkOption {
                  type = lib.types.bool;
                  default = false;
                  description = "Whether a SCAS update also ingests ETSI PDFs; SCAS-only.";
                };
                latestOnly = lib.mkOption {
                  type = lib.types.nullOr lib.types.bool;
                  default = null;
                  description = "Restrict a SCAS update to latest document versions when set; SCAS-only.";
                };
                refreshVerzeichnisse = lib.mkOption {
                  type = lib.types.bool;
                  default = false;
                  description = "Whether a SCAS AIS report update refreshes the Verzeichnisse input; SCAS-only.";
                };
                documents = lib.mkOption {
                  type = lib.types.listOf lib.types.str;
                  default = [ ];
                  description = "Document selection for a specs job; entries must be non-empty and match [A-Za-z0-9.-]+ (for example `33.128`). Required non-empty for `operation = \"fetch\"`; sync may omit it.";
                };
                purge = lib.mkOption {
                  type = lib.types.nullOr lib.types.bool;
                  default = null;
                  description = "Optional Specs downloader `purge` override for a specs job; null keeps the Specs role default.";
                };
                preferPdf = lib.mkOption {
                  type = lib.types.nullOr lib.types.bool;
                  default = null;
                  description = "Optional Specs downloader `prefer_pdf` override for a specs job; null keeps the Specs role default.";
                };
                force = lib.mkOption {
                  type = lib.types.nullOr lib.types.bool;
                  default = null;
                  description = "Optional Specs downloader `force` override for a specs job; null keeps the Specs role default.";
                };
                dryRun = lib.mkOption {
                  type = lib.types.nullOr lib.types.bool;
                  default = null;
                  description = "Optional Specs downloader `dry_run` override for a specs job; null keeps the Specs role default.";
                };
              };
            }
          );
          default = { };
          description = ''
            Configured Hub jobs keyed by job name, generated as
            `[hub.jobs.<name>]`. Names must match `[A-Za-z0-9_-]+` and be at
            most 64 bytes. Command jobs run a non-empty fixed argv; scas jobs
            trigger the SCAS internal operation and must not define a command;
            specs jobs trigger the Specs internal fetch/sync operation through
            `[hub.peers] specs` (no new direct file access) and must not define
            a command or SCAS-only settings.
          '';
        };
        actions = lib.mkOption {
          type = lib.types.attrsOf (
            lib.types.submodule {
              options = {
                label = lib.mkOption {
                  type = lib.types.str;
                  default = "";
                  description = "Optional action button label.";
                };
                description = lib.mkOption {
                  type = lib.types.str;
                  default = "";
                  description = "Optional one-line action description.";
                };
                type = lib.mkOption {
                  type = lib.types.enum [
                    "command"
                    "job"
                    "http"
                  ];
                  default = "command";
                  description = "Allow-listed action implementation: fixed `command`, existing Hub `job`, or `http` request.";
                };
                confirm = lib.mkOption {
                  type = lib.types.bool;
                  default = false;
                  description = "Ask for confirmation before running the action.";
                };
                timeout = lib.mkOption {
                  type = lib.types.int;
                  default = 3600;
                  description = "Seconds before the action is stopped (greater than zero).";
                };
                job = lib.mkOption {
                  type = lib.types.nullOr lib.types.str;
                  default = null;
                  description = "Existing Hub job name for a job action; rejected for command/http actions.";
                };
                command = lib.mkOption {
                  type = lib.types.listOf lib.types.str;
                  default = [ ];
                  description = "Fixed argv for a command action (required non-empty); must be empty for job/http actions.";
                };
                cwd = lib.mkOption {
                  type = lib.types.nullOr lib.types.str;
                  default = null;
                  description = "Optional absolute working directory for a command or job action.";
                };
                env = lib.mkOption {
                  type = lib.types.attrsOf lib.types.str;
                  default = { };
                  description = "Extra environment for an action; names non-empty without `=` or control characters (values without NUL).";
                };
                url = lib.mkOption {
                  type = lib.types.str;
                  default = "";
                  description = "Absolute http(s) URL for an http action; must be empty for command/job actions.";
                };
                method = lib.mkOption {
                  type = lib.types.str;
                  default = "POST";
                  description = "HTTP method for an http action: GET, POST, PUT, PATCH or DELETE (case-insensitive).";
                };
                body = lib.mkOption {
                  type = lib.types.str;
                  default = "";
                  description = "Plain request body for an http action; must not be set together with `json`.";
                };
                json = lib.mkOption {
                  type = lib.types.nullOr (lib.types.attrsOf lib.types.anything);
                  default = null;
                  description = "JSON object body for an http action, generated as a TOML table; must not be set together with `body`.";
                };
                headers = lib.mkOption {
                  type = lib.types.attrsOf lib.types.str;
                  default = { };
                  description = "Extra HTTP headers for an action; names must be HTTP tokens up to 128 bytes and values single-line without control characters.";
                };
              };
            }
          );
          default = { };
          description = ''
            Allow-listed Hub actions keyed by action name, generated as
            `[hub.actions.<name>]`. Names must match `[A-Za-z0-9_-]+` and be at
            most 64 bytes. Job actions must reference an existing Hub job;
            command actions take a fixed argv; HTTP actions take an absolute
            http(s) URL, method, optional body or JSON table and safe headers.
          '';
        };
        daily = {
          enable = lib.mkOption {
            type = lib.types.bool;
            default = false;
            description = ''
              Enable the Hub daily systemd timer (`glue-hub-daily`). When
              enabled, the oneshot service runs
              `glue -c /etc/glue/hub.toml daily`, executing configured daily
              jobs and sending digest mail when watched changes or failures
              require notification. Defaults to false as an opt-in deployment
              choice.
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
        sync = {
          enable = lib.mkOption {
            type = lib.types.bool;
            default = false;
            description = ''
              Enable the scheduled Specs sync systemd timer
              (`glue-specs-sync`). The oneshot service is a thin `curl` client
              of the Specs role internal API over its Unix socket
              (`POST /internal/v1/specs/sync`, then polls
              `GET /internal/v1/specs/operations/{id}`). Defaults to false.
            '';
          };
          interval = lib.mkOption {
            type = lib.types.str;
            default = "Sun *-*-* 03:00:00";
            description = "systemd `OnCalendar` expression for the Specs sync timer.";
          };
          randomizedDelaySec = lib.mkOption {
            type = lib.types.str;
            default = "1h";
            description = "Random delay added to the Specs sync timer run.";
          };
          persistent = lib.mkOption {
            type = lib.types.bool;
            default = true;
            description = "Run the Specs sync timer after downtime if a trigger was missed.";
          };
          releases = lib.mkOption {
            type = lib.types.str;
            default = "";
            description = ''
              Optional comma-separated release filter (single ASCII letter or
              digit tokens, for example `g,h`; empty means latest overall).
              When non-empty, `SPEC_BUTLER_RELEASES` is added to the generated
              environment of the Specs role service and the sync service. The
              explicit sync option takes precedence over the same variable in
              `extraEnvironment`; a runtime `extraEnvironmentFile` is loaded by
              systemd and can still override it.
            '';
          };
          purge = lib.mkOption {
            type = lib.types.nullOr lib.types.bool;
            default = null;
            description = "Tri-state `purge` flag sent to the Specs sync endpoint when set.";
          };
          preferPdf = lib.mkOption {
            type = lib.types.nullOr lib.types.bool;
            default = null;
            description = "Tri-state `prefer_pdf` flag sent to the Specs sync endpoint when set.";
          };
          force = lib.mkOption {
            type = lib.types.bool;
            default = false;
            description = "Send `force: true` to the Specs sync endpoint when enabled.";
          };
          dryRun = lib.mkOption {
            type = lib.types.bool;
            default = false;
            description = "Send `dry_run: true` to the Specs sync endpoint when enabled.";
          };
          timeoutSecs = lib.mkOption {
            type = lib.types.int;
            default = 3600;
            description = "Overall poll deadline for the sync operation in seconds (greater than zero).";
          };
          pollIntervalSecs = lib.mkOption {
            type = lib.types.int;
            default = 5;
            description = "Operation status poll interval in seconds (greater than zero).";
          };
        };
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
        trashDir = mkPathOption "Meetings supervisor session trash/archive directory." (
          "${config.services.glue.stateDir}/meetings/trash"
        );
        logsDir = mkPathOption "Meetings supervisor and session logs directory." (
          "${config.services.glue.stateDir}/meetings/logs"
        );
        locksDir = mkPathOption "Meetings supervisor cross-process locks directory." (
          "${config.services.glue.stateDir}/meetings/locks"
        );
        maxSessions = lib.mkOption {
          type = lib.types.int;
          default = 32;
          description = ''
            Maximum registered Mirko sessions (default 32, matching glue-core
            `meetings.max_sessions`). Must be greater than zero. Sessions are
            not declared in Nix config; they are created through the Hub and
            supervised at runtime.
          '';
        };
        restartBackoffBaseSecs = lib.mkOption {
          type = lib.types.int;
          default = 2;
          description = "Initial session restart backoff delay in seconds (greater than zero).";
        };
        restartBackoffMaxSecs = lib.mkOption {
          type = lib.types.int;
          default = 300;
          description = ''
            Session restart backoff ceiling in seconds (greater than zero and
            greater than or equal to `restartBackoffBaseSecs`).
          '';
        };
        maxRestartAttempts = lib.mkOption {
          type = lib.types.int;
          default = 8;
          description = "Restart attempts per session before reporting a failed state (greater than zero).";
        };
        healthCheckIntervalSecs = lib.mkOption {
          type = lib.types.int;
          default = 10;
          description = "Supervisor session health-check interval in seconds (greater than zero).";
        };
        mailScanIntervalSecs = lib.mkOption {
          type = lib.types.int;
          default = 300;
          description = ''
            Supervisor central mail scan interval in seconds (greater than
            zero). Keep `mailScan.interval` aligned with this value; the
            default timer fires every five minutes (300 seconds).
          '';
        };
        gatewayMaxRequestBytes = lib.mkOption {
          type = lib.types.int;
          default = 1048576;
          description = "Public gateway request body limit in bytes (default 1 MiB, greater than zero).";
        };
        mailScan = {
          enable = lib.mkOption {
            type = lib.types.bool;
            default = true;
            description = ''
              Enable the periodic Meetings supervisor central mail-scan systemd
              timer (`glue-meetings-mail-scan`). The oneshot service is a thin
              `curl` client of the supervisor internal API over its Unix socket
              (`POST /internal/v1/meetings/mail/scan`). Defaults to true because
              periodic shared mail ingestion is required when the supervisor is
              enabled; the units are only generated when
              `meetingsSupervisor.enable` is true. Set to false to rely solely
              on manual/API-triggered scans.
            '';
          };
          interval = lib.mkOption {
            type = lib.types.str;
            default = "*:0/5";
            description = ''
              systemd `OnCalendar` expression for the mail scan timer. Defaults
              to every five minutes, matching `mailScanIntervalSecs = 300`.
            '';
          };
          randomizedDelaySec = lib.mkOption {
            type = lib.types.str;
            default = "30s";
            description = "Random delay added to the mail scan timer run.";
          };
          persistent = lib.mkOption {
            type = lib.types.bool;
            default = true;
            description = "Run the mail scan timer after downtime if a trigger was missed.";
          };
        };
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
      stateDir = supervisorStateDir;
    }
  ];

  enabledEntries = builtins.filter (entry: entry.cfg.enable) roleEntries;
  hubEntry = builtins.head (builtins.filter (entry: entry.key == "hub") roleEntries);
  specsEntry = builtins.head (builtins.filter (entry: entry.key == "specs") roleEntries);
  statsEntry = builtins.head (builtins.filter (entry: entry.key == "stats") roleEntries);
  meetingsSupervisorEntry = builtins.head (
    builtins.filter (entry: entry.key == "meetingsSupervisor") roleEntries
  );

  # The Hub aggregates events from the supervisor when both roles are enabled.
  # Explicit `hub.peers.supervisor` overrides are preserved.
  effectiveHubPeers =
    cfg.hub.peers
    //
      lib.optionalAttrs (cfg.hub.enable && cfg.meetingsSupervisor.enable && !(cfg.hub.peers ? supervisor))
        {
          supervisor = cfg.meetingsSupervisor.internalListener;
        };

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
        cfg.meetingsSupervisor.trashDir
        cfg.meetingsSupervisor.logsDir
        cfg.meetingsSupervisor.locksDir
        supervisorRunDir
        supervisorRunSessionsDir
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
        cfg.meetingsSupervisor.trashDir
        cfg.meetingsSupervisor.logsDir
        cfg.meetingsSupervisor.locksDir
        supervisorRunDir
        supervisorRunSessionsDir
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

  # Generated Hub config fragments. Optional fields are omitted when empty,
  # null or at their Rust schema default so minimal deployments stay small.
  hubAppsConfig = map (
    app:
    {
      inherit (app)
        name
        url
        description
        category
        icon
        ;
    }
    // lib.optionalAttrs (app.healthUrl != null) {
      health_url = app.healthUrl;
    }
    // lib.optionalAttrs (app.statusUrl != null) {
      status_url = app.statusUrl;
    }
  ) cfg.hub.apps;

  hubWatchlistConfig =
    lib.optionalAttrs (cfg.hub.watchlist.specs != [ ]) {
      specs = cfg.hub.watchlist.specs;
    }
    // lib.optionalAttrs (cfg.hub.watchlist.scas != [ ]) {
      scas = cfg.hub.watchlist.scas;
    }
    // lib.optionalAttrs (cfg.hub.watchlist.kinds != [ ]) {
      kinds = cfg.hub.watchlist.kinds;
    };

  hubNotifyConfigured =
    cfg.hub.notify.enabled
    || cfg.hub.notify.host != "localhost"
    || cfg.hub.notify.port != 25
    || cfg.hub.notify.starttls
    || cfg.hub.notify.ssl
    || cfg.hub.notify.username != ""
    || cfg.hub.notify.passwordFile != null
    || cfg.hub.notify.passwordEnv != null
    || cfg.hub.notify.sender != "3gpp-hub@localhost"
    || cfg.hub.notify.recipients != [ ]
    || cfg.hub.notify.subjectPrefix != "[3GPP Hub]";

  hubNotifyConfig = {
    inherit (cfg.hub.notify)
      enabled
      host
      port
      starttls
      ssl
      username
      sender
      recipients
      ;
    subject_prefix = cfg.hub.notify.subjectPrefix;
  }
  // lib.optionalAttrs (cfg.hub.notify.passwordFile != null) {
    password_file = cfg.hub.notify.passwordFile;
  }
  // lib.optionalAttrs (cfg.hub.notify.passwordEnv != null) {
    password_env = cfg.hub.notify.passwordEnv;
  };

  hubJobConfig =
    job:
    lib.optionalAttrs (job.description != "") {
      description = job.description;
    }
    // {
      type = job.type;
      schedule = job.schedule;
    }
    // lib.optionalAttrs (job.command != [ ]) {
      command = job.command;
    }
    // lib.optionalAttrs (job.cwd != null) {
      cwd = job.cwd;
    }
    // lib.optionalAttrs (job.env != { }) {
      env = job.env;
    }
    // {
      timeout = job.timeout;
    }
    // lib.optionalAttrs (job.operation != null) {
      operation = job.operation;
    }
    // lib.optionalAttrs job.runEtsi {
      run_etsi = true;
    }
    // lib.optionalAttrs (job.latestOnly != null) {
      latest_only = job.latestOnly;
    }
    // lib.optionalAttrs job.refreshVerzeichnisse {
      refresh_verzeichnisse = true;
    }
    // lib.optionalAttrs (job.documents != [ ]) {
      documents = job.documents;
    }
    // lib.optionalAttrs (job.purge != null) {
      purge = job.purge;
    }
    // lib.optionalAttrs (job.preferPdf != null) {
      prefer_pdf = job.preferPdf;
    }
    // lib.optionalAttrs (job.force != null) {
      force = job.force;
    }
    // lib.optionalAttrs (job.dryRun != null) {
      dry_run = job.dryRun;
    };

  hubJobsConfig = lib.mapAttrs (_: hubJobConfig) cfg.hub.jobs;

  hubActionConfig =
    action:
    {
      label = action.label;
      description = action.description;
      type = action.type;
      confirm = action.confirm;
      timeout = action.timeout;
      url = action.url;
      method = action.method;
      body = action.body;
    }
    // lib.optionalAttrs (action.job != null) {
      job = action.job;
    }
    // lib.optionalAttrs (action.type == "command") {
      command = action.command;
    }
    // lib.optionalAttrs (action.cwd != null) {
      cwd = action.cwd;
    }
    // lib.optionalAttrs (action.env != { }) {
      env = action.env;
    }
    // lib.optionalAttrs (action.json != null) {
      json = action.json;
    }
    // lib.optionalAttrs (action.headers != { }) {
      headers = action.headers;
    };

  hubActionsConfig = lib.mapAttrs (_: hubActionConfig) cfg.hub.actions;

  hubConfigured =
    cfg.hub.meetingWindows != [ ]
    || effectiveHubPeers != { }
    || cfg.hub.scasPublicUrl != null
    || cfg.hub.mirkoPublicUrl != null
    || cfg.hub.apps != [ ]
    || cfg.hub.watchlist.specs != [ ]
    || cfg.hub.watchlist.scas != [ ]
    || cfg.hub.watchlist.kinds != [ ]
    || hubNotifyConfigured
    || cfg.hub.jobs != { }
    || cfg.hub.actions != { };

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
        lib.optionalAttrs hubConfigured {
          hub =
            lib.optionalAttrs (cfg.hub.meetingWindows != [ ]) {
              meeting_windows = map (window: {
                inherit (window) label start end;
                end_day_inclusive = window.endDayInclusive;
              }) cfg.hub.meetingWindows;
            }
            // lib.optionalAttrs (effectiveHubPeers != { }) {
              peers = effectiveHubPeers;
            }
            // lib.optionalAttrs (cfg.hub.scasPublicUrl != null) {
              scas_public_url = cfg.hub.scasPublicUrl;
            }
            // lib.optionalAttrs (cfg.hub.mirkoPublicUrl != null) {
              mirko_public_url = cfg.hub.mirkoPublicUrl;
            }
            // lib.optionalAttrs (cfg.hub.apps != [ ]) {
              apps = hubAppsConfig;
            }
            //
              lib.optionalAttrs
                (cfg.hub.watchlist.specs != [ ] || cfg.hub.watchlist.scas != [ ] || cfg.hub.watchlist.kinds != [ ])
                {
                  watchlist = hubWatchlistConfig;
                }
            // lib.optionalAttrs hubNotifyConfigured {
              notify = hubNotifyConfig;
            }
            // lib.optionalAttrs (cfg.hub.jobs != { }) {
              jobs = hubJobsConfig;
            }
            // lib.optionalAttrs (cfg.hub.actions != { }) {
              actions = hubActionsConfig;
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
            trash_dir = cfg.meetingsSupervisor.trashDir;
            logs_dir = cfg.meetingsSupervisor.logsDir;
            locks_dir = cfg.meetingsSupervisor.locksDir;
            max_sessions = cfg.meetingsSupervisor.maxSessions;
            restart_backoff_base_secs = cfg.meetingsSupervisor.restartBackoffBaseSecs;
            restart_backoff_max_secs = cfg.meetingsSupervisor.restartBackoffMaxSecs;
            max_restart_attempts = cfg.meetingsSupervisor.maxRestartAttempts;
            health_check_interval_secs = cfg.meetingsSupervisor.healthCheckIntervalSecs;
            mail_scan_interval_secs = cfg.meetingsSupervisor.mailScanIntervalSecs;
            gateway_max_request_bytes = cfg.meetingsSupervisor.gatewayMaxRequestBytes;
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

  hubJobAssertions = lib.concatMap (
    name:
    let
      job = cfg.hub.jobs.${name};
      base = "services.glue.hub.jobs.${name}";
      isCommand = job.type == "command";
      isScas = job.type == "scas";
      isSpecs = job.type == "specs";
    in
    [
      {
        assertion = job.timeout > 0;
        message = "${base}.timeout must be greater than zero.";
      }
      {
        assertion = job.cwd == null || isSafeAbsolutePath job.cwd;
        message = "${base}.cwd must be an absolute path without `..`.";
      }
      {
        assertion = isValidEnvMap job.env;
        message = "${base}.env: variable names must be non-empty without `=`, control characters or NUL (values must not contain NUL).";
      }
    ]
    ++ lib.optional isCommand {
      assertion = isValidCommand job.command;
      message = "${base}.command must be a non-empty fixed argv with a non-empty argv[0] and no NUL bytes.";
    }
    ++ lib.optionals isCommand [
      {
        assertion = job.operation == null || job.operation == "update";
        message = "${base}.operation: SCAS operations are only valid for scas jobs.";
      }
      {
        assertion = !job.runEtsi;
        message = "${base}.run_etsi is only valid for scas jobs.";
      }
      {
        assertion = job.latestOnly == null;
        message = "${base}.latest_only is only valid for scas jobs.";
      }
      {
        assertion = !job.refreshVerzeichnisse;
        message = "${base}.refresh_verzeichnisse is only valid for scas jobs.";
      }
    ]
    ++ lib.optionals (isCommand || isScas) [
      {
        assertion = job.operation != "sync" && job.operation != "fetch";
        message = "${base}.operation: specs operations are only valid for specs jobs.";
      }
      {
        assertion = job.documents == [ ];
        message = "${base}.documents is only valid for specs jobs.";
      }
      {
        assertion = job.purge == null;
        message = "${base}.purge is only valid for specs jobs.";
      }
      {
        assertion = job.preferPdf == null;
        message = "${base}.prefer_pdf is only valid for specs jobs.";
      }
      {
        assertion = job.force == null;
        message = "${base}.force is only valid for specs jobs.";
      }
      {
        assertion = job.dryRun == null;
        message = "${base}.dry_run is only valid for specs jobs.";
      }
    ]
    ++ lib.optional isScas {
      assertion = job.command == [ ];
      message = "${base}.command must be empty for scas jobs.";
    }
    ++ lib.optional isSpecs {
      assertion = job.command == [ ];
      message = "${base}.command must be empty for specs jobs.";
    }
    ++ lib.optionals isSpecs [
      {
        assertion = job.operation == null || job.operation == "sync" || job.operation == "fetch";
        message = "${base}.operation: SCAS operations are only valid for scas jobs.";
      }
      {
        assertion = !job.runEtsi;
        message = "${base}.run_etsi is only valid for scas jobs.";
      }
      {
        assertion = job.latestOnly == null;
        message = "${base}.latest_only is only valid for scas jobs.";
      }
      {
        assertion = !job.refreshVerzeichnisse;
        message = "${base}.refresh_verzeichnisse is only valid for scas jobs.";
      }
      {
        assertion = lib.all isSpecsDocument job.documents;
        message = "${base}.documents entries must be non-empty and match [A-Za-z0-9.-]+.";
      }
      {
        assertion = !(job.operation == "fetch" && job.documents == [ ]);
        message = "${base}.documents: specs fetch job requires at least one document.";
      }
    ]
  ) (builtins.attrNames cfg.hub.jobs);

  hubActionAssertions = lib.concatMap (
    name:
    let
      action = cfg.hub.actions.${name};
      base = "services.glue.hub.actions.${name}";
      isJob = action.type == "job";
      isCommand = action.type == "command";
      isHttp = action.type == "http";
      hasConfiguredJob =
        action.job != null && lib.strings.trim action.job != "" && builtins.hasAttr action.job cfg.hub.jobs;
    in
    [
      {
        assertion = action.timeout > 0;
        message = "${base}.timeout must be greater than zero.";
      }
      {
        assertion = action.cwd == null || isSafeAbsolutePath action.cwd;
        message = "${base}.cwd must be an absolute path without `..`.";
      }
      {
        assertion = isValidEnvMap action.env;
        message = "${base}.env: variable names must be non-empty without `=`, control characters or NUL (values must not contain NUL).";
      }
      {
        assertion = isValidHeaderMap action.headers;
        message = "${base}.headers: header names must be HTTP tokens of at most 128 bytes and values must be single-line without control characters or NUL.";
      }
    ]
    ++ lib.optionals isJob [
      {
        assertion = hasConfiguredJob;
        message = "${base}.job must reference an existing configured Hub job.";
      }
      {
        assertion = action.command == [ ];
        message = "${base}.command must be empty for job actions.";
      }
      {
        assertion = action.url == "";
        message = "${base}.url must be empty for job actions.";
      }
      {
        assertion = action.body == "";
        message = "${base}.body must be empty for job actions.";
      }
      {
        assertion = action.json == null;
        message = "${base}.json must not be set for job actions.";
      }
    ]
    ++ lib.optionals isCommand [
      {
        assertion = isValidCommand action.command;
        message = "${base}.command must be a non-empty fixed argv with a non-empty argv[0] and no NUL bytes.";
      }
      {
        assertion = action.job == null;
        message = "${base}.job must be null for command actions.";
      }
      {
        assertion = action.url == "";
        message = "${base}.url must be empty for command actions.";
      }
      {
        assertion = action.body == "";
        message = "${base}.body must be empty for command actions.";
      }
      {
        assertion = action.json == null;
        message = "${base}.json must not be set for command actions.";
      }
    ]
    ++ lib.optionals isHttp [
      {
        assertion = isAbsoluteHttpUrl action.url;
        message = "${base}.url must be an absolute http:// or https:// URL with a host, without whitespace, control characters or backslashes.";
      }
      {
        assertion = isHttpMethod action.method;
        message = "${base}.method must be GET, POST, PUT, PATCH or DELETE.";
      }
      {
        assertion = action.json == null || builtins.isAttrs action.json;
        message = "${base}.json must be a TOML/JSON object table when set.";
      }
      {
        assertion = action.json == null || action.body == "";
        message = "${base}.json must not be set together with a non-empty `body`.";
      }
      {
        assertion = action.command == [ ];
        message = "${base}.command must be empty for http actions.";
      }
    ]
  ) (builtins.attrNames cfg.hub.actions);

  hubAssertions = [
    {
      assertion = lib.all (app: lib.strings.trim app.name != "") cfg.hub.apps;
      message = "services.glue.hub.apps: each app name must not be empty.";
    }
    {
      assertion = isUnique (map (app: lib.toLower (lib.strings.trim app.name)) cfg.hub.apps);
      message = "services.glue.hub.apps: app names must be unique (case-insensitive).";
    }
    {
      assertion = lib.all (app: isPublicUrl app.url) cfg.hub.apps;
      message = "services.glue.hub.apps[].url must be an absolute http(s) URL or an absolute path prefix starting with `/` without whitespace, control characters, backslashes or `..` segments.";
    }
    {
      assertion = lib.all (app: app.healthUrl == null || isPublicUrl app.healthUrl) cfg.hub.apps;
      message = "services.glue.hub.apps[].healthUrl must be null or a valid public http(s) URL/path.";
    }
    {
      assertion = lib.all (app: app.statusUrl == null || isPublicUrl app.statusUrl) cfg.hub.apps;
      message = "services.glue.hub.apps[].statusUrl must be null or a valid public http(s) URL/path.";
    }
    {
      assertion = lib.all (app: isSafeHubIcon app.icon) cfg.hub.apps;
      message = "services.glue.hub.apps[].icon must be empty or a relative display path without whitespace, control characters, backslashes, a leading `/` or `..` segments (at most 128 bytes).";
    }
    {
      assertion = lib.all isWatchlistSpecEntry cfg.hub.watchlist.specs;
      message = "services.glue.hub.watchlist.specs entries must be non-empty and match [A-Za-z0-9.-]+.";
    }
    {
      assertion = lib.all isWatchlistSpecEntry cfg.hub.watchlist.scas;
      message = "services.glue.hub.watchlist.scas entries must be non-empty and match [A-Za-z0-9.-]+.";
    }
    {
      assertion = lib.all isWatchlistKindEntry cfg.hub.watchlist.kinds;
      message = "services.glue.hub.watchlist.kinds entries must be non-empty and match [A-Za-z0-9_.-]+.";
    }
    {
      assertion = cfg.hub.notify.port >= 1 && cfg.hub.notify.port <= 65535;
      message = "services.glue.hub.notify.port must be between 1 and 65535.";
    }
    {
      assertion = !(cfg.hub.notify.starttls && cfg.hub.notify.ssl);
      message = "services.glue.hub.notify.starttls and services.glue.hub.notify.ssl must not both be enabled.";
    }
    {
      assertion = isSafeHubHost cfg.hub.notify.host;
      message = "services.glue.hub.notify.host must be a non-empty host name without whitespace, control characters or path separators.";
    }
    {
      assertion =
        lib.strings.trim cfg.hub.notify.sender != "" && !(hasControlCharacter cfg.hub.notify.sender);
      message = "services.glue.hub.notify.sender must be non-empty and single-line without control characters.";
    }
    {
      assertion = lib.all (
        recipient:
        lib.strings.trim recipient != "" && !(hasControlCharacter recipient) && lib.hasInfix "@" recipient
      ) cfg.hub.notify.recipients;
      message = "services.glue.hub.notify.recipients entries must be non-empty single-line email addresses containing `@`.";
    }
    {
      assertion = !cfg.hub.notify.enabled || cfg.hub.notify.recipients != [ ];
      message = "services.glue.hub.notify.enabled requires at least one recipient.";
    }
    {
      assertion = !(hasControlCharacter cfg.hub.notify.subjectPrefix);
      message = "services.glue.hub.notify.subjectPrefix must be single-line without control characters.";
    }
    {
      assertion = cfg.hub.notify.passwordFile == null || isRuntimeSecretPath cfg.hub.notify.passwordFile;
      message = "services.glue.hub.notify.passwordFile must be an absolute runtime file path outside the Nix store without `..`.";
    }
    {
      assertion = cfg.hub.notify.passwordEnv == null || isEnvVarName cfg.hub.notify.passwordEnv;
      message = "services.glue.hub.notify.passwordEnv must match [A-Za-z_][A-Za-z0-9_]*.";
    }
    {
      assertion = lib.all isHubIdentifier (builtins.attrNames cfg.hub.jobs);
      message = "services.glue.hub.jobs: job names must be non-empty and match [A-Za-z0-9_-]+ (at most 64 bytes).";
    }
    {
      assertion = lib.all isHubIdentifier (builtins.attrNames cfg.hub.actions);
      message = "services.glue.hub.actions: action names must be non-empty and match [A-Za-z0-9_-]+ (at most 64 bytes).";
    }
  ]
  ++ hubJobAssertions
  ++ hubActionAssertions;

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
      assertion = isNonEmptySingleLine cfg.hub.daily.interval;
      message = "services.glue.hub.daily.interval must be a non-empty single-line systemd OnCalendar expression.";
    }
    {
      assertion = isSystemdTimeSpan cfg.hub.daily.randomizedDelaySec;
      message = "services.glue.hub.daily.randomizedDelaySec must be a systemd time span such as `1h` or `30min`.";
    }
    {
      assertion = !cfg.specs.sync.enable || cfg.specs.enable;
      message = "services.glue.specs.sync.enable requires services.glue.specs.enable.";
    }
    {
      assertion = isNonEmptySingleLine cfg.specs.sync.interval;
      message = "services.glue.specs.sync.interval must be a non-empty single-line systemd OnCalendar expression.";
    }
    {
      assertion = isSystemdTimeSpan cfg.specs.sync.randomizedDelaySec;
      message = "services.glue.specs.sync.randomizedDelaySec must be a systemd time span such as `1h` or `30min`.";
    }
    {
      assertion = cfg.specs.sync.timeoutSecs > 0;
      message = "services.glue.specs.sync.timeoutSecs must be greater than zero.";
    }
    {
      assertion = cfg.specs.sync.pollIntervalSecs > 0;
      message = "services.glue.specs.sync.pollIntervalSecs must be greater than zero.";
    }
    {
      assertion = isValidSpecsReleaseList cfg.specs.sync.releases;
      message = "services.glue.specs.sync.releases must be empty or a comma-separated list of single [A-Za-z0-9] release tokens without whitespace or control characters.";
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
        && isSafeAbsolutePath effectiveHubPeers.${name}
      ) (builtins.attrNames effectiveHubPeers);
      message = "services.glue.hub.peers: names must be non-empty `[A-Za-z0-9_-]+` and not `hub`; paths must be absolute without `..`.";
    }
    {
      assertion = cfg.hub.mirkoPublicUrl == null || isPublicUrl cfg.hub.mirkoPublicUrl;
      message = "services.glue.hub.mirkoPublicUrl must be an absolute http(s) URL or an absolute path prefix starting with `/` without whitespace, control characters, backslashes or `..` segments.";
    }
    {
      assertion = cfg.hub.scasPublicUrl == null || isPublicUrl cfg.hub.scasPublicUrl;
      message = "services.glue.hub.scasPublicUrl must be an absolute http(s) URL or an absolute path prefix starting with `/` without whitespace, control characters, backslashes or `..` segments.";
    }
    {
      assertion = !cfg.meetingsSupervisor.enable || cfg.meetingsSupervisor.maxSessions > 0;
      message = "services.glue.meetingsSupervisor.maxSessions must be greater than zero.";
    }
    {
      assertion = !cfg.meetingsSupervisor.enable || cfg.meetingsSupervisor.restartBackoffBaseSecs > 0;
      message = "services.glue.meetingsSupervisor.restartBackoffBaseSecs must be greater than zero.";
    }
    {
      assertion =
        !cfg.meetingsSupervisor.enable
        || (
          cfg.meetingsSupervisor.restartBackoffMaxSecs > 0
          && cfg.meetingsSupervisor.restartBackoffMaxSecs >= cfg.meetingsSupervisor.restartBackoffBaseSecs
        );
      message = "services.glue.meetingsSupervisor.restartBackoffMaxSecs must be greater than zero and greater than or equal to restartBackoffBaseSecs.";
    }
    {
      assertion = !cfg.meetingsSupervisor.enable || cfg.meetingsSupervisor.maxRestartAttempts > 0;
      message = "services.glue.meetingsSupervisor.maxRestartAttempts must be greater than zero.";
    }
    {
      assertion = !cfg.meetingsSupervisor.enable || cfg.meetingsSupervisor.healthCheckIntervalSecs > 0;
      message = "services.glue.meetingsSupervisor.healthCheckIntervalSecs must be greater than zero.";
    }
    {
      assertion = !cfg.meetingsSupervisor.enable || cfg.meetingsSupervisor.mailScanIntervalSecs > 0;
      message = "services.glue.meetingsSupervisor.mailScanIntervalSecs must be greater than zero.";
    }
    {
      assertion = !cfg.meetingsSupervisor.enable || cfg.meetingsSupervisor.gatewayMaxRequestBytes > 0;
      message = "services.glue.meetingsSupervisor.gatewayMaxRequestBytes must be greater than zero.";
    }
    {
      assertion =
        !cfg.meetingsSupervisor.enable
        || isUnique [
          supervisorStateDir
          cfg.meetingsSupervisor.sessionsDir
          cfg.meetingsSupervisor.mailStoreDir
          cfg.meetingsSupervisor.registryPath
          cfg.meetingsSupervisor.trashDir
          cfg.meetingsSupervisor.logsDir
          cfg.meetingsSupervisor.locksDir
          supervisorRunDir
          supervisorRunSessionsDir
        ];
      message = "services.glue.meetingsSupervisor: state, session, mail, registry, trash, logs, locks and run paths must be distinct.";
    }
    {
      assertion = isNonEmptySingleLine cfg.meetingsSupervisor.mailScan.interval;
      message = "services.glue.meetingsSupervisor.mailScan.interval must be a non-empty single-line systemd OnCalendar expression.";
    }
    {
      assertion = isSystemdTimeSpan cfg.meetingsSupervisor.mailScan.randomizedDelaySec;
      message = "services.glue.meetingsSupervisor.mailScan.randomizedDelaySec must be a systemd time span such as `30s` or `1min`.";
    }
  ]
  ++ hubAssertions
  ++ lib.concatMap pathAssertions enabledEntries;

  roleEffectiveEnvironment =
    entry:
    entry.cfg.extraEnvironment
    // lib.optionalAttrs (entry.key == "specs" && cfg.specs.sync.releases != "") {
      SPEC_BUTLER_RELEASES = cfg.specs.sync.releases;
    };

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
      ++ lib.mapAttrsToList (name: value: "${name}=${value}") (roleEffectiveEnvironment entry);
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
    # The supervisor spawns `glue meeting --session ...` children via PATH; make
    # the packaged binary available while sessions inherit the same user/env.
    path = lib.optional (entry.key == "meetingsSupervisor") cfg.package;
    serviceConfig =
      hardeningFor entry
      // {
        ExecStart = "${cfg.package}/bin/glue -c /etc/glue/${entry.role}.toml serve --role ${entry.role}";
        Restart = "always";
        RestartSec = 3;
      }
      # Sessions run as supervisor-owned child processes and must survive a
      # supervisor stop/restart for S7-08 reconciliation to adopt them.
      // lib.optionalAttrs (entry.key == "meetingsSupervisor") {
        KillMode = "process";
      };
  };

  dailyService = lib.optionalAttrs (cfg.hub.enable && cfg.hub.daily.enable) {
    glue-hub-daily = {
      description = "Glue Hub daily operations";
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
      description = "Glue Hub daily operations timer";
      wantedBy = [ "timers.target" ];
      timerConfig = {
        OnCalendar = cfg.hub.daily.interval;
        Persistent = true;
        RandomizedDelaySec = cfg.hub.daily.randomizedDelaySec;
      };
    };
  };

  specsSyncPayload = lib.filterAttrs (_: value: value != null) {
    purge = cfg.specs.sync.purge;
    prefer_pdf = cfg.specs.sync.preferPdf;
    force = if cfg.specs.sync.force then true else null;
    dry_run = if cfg.specs.sync.dryRun then true else null;
  };
  specsSyncPayloadJson = builtins.toJSON specsSyncPayload;
  specsSyncMaxPolls =
    (cfg.specs.sync.timeoutSecs + cfg.specs.sync.pollIntervalSecs - 1)
    / cfg.specs.sync.pollIntervalSecs;

  specsSyncScript = pkgs.writeShellScript "glue-specs-sync" ''
    set -euo pipefail
    operation_id="$(
      ${pkgs.curl}/bin/curl --fail --silent --show-error --unix-socket ${lib.escapeShellArg cfg.specs.internalListener} -X POST -H 'Content-Type: application/json' -d ${lib.escapeShellArg specsSyncPayloadJson} http://localhost/internal/v1/specs/sync \
        | ${pkgs.jq}/bin/jq -er '.operation.id'
    )"
    attempt=0
    while [ "$attempt" -lt ${toString specsSyncMaxPolls} ]; do
      ${pkgs.coreutils}/bin/sleep ${toString cfg.specs.sync.pollIntervalSecs}
      attempt=$((attempt + 1))
      operation="$(${pkgs.curl}/bin/curl --fail --silent --show-error --unix-socket ${lib.escapeShellArg cfg.specs.internalListener} "http://localhost/internal/v1/specs/operations/$operation_id")"
      status="$(printf '%s' "$operation" | ${pkgs.jq}/bin/jq -r '.status // empty')"
      case "$status" in
        succeeded)
          exit 0
          ;;
        queued|running)
          ;;
        failed|interrupted|cancelled)
          error="$(printf '%s' "$operation" | ${pkgs.jq}/bin/jq -r '.error // "unknown error"')"
          printf 'glue specs sync operation %s %s: %s\n' "$operation_id" "$status" "$error" >&2
          exit 1
          ;;
        *)
          printf 'glue specs sync operation %s returned unknown status: %s\n' "$operation_id" "$status" >&2
          exit 1
          ;;
      esac
    done
    printf 'glue specs sync operation %s timed out after %s seconds\n' "$operation_id" "${toString cfg.specs.sync.timeoutSecs}" >&2
    exit 1
  '';

  specsSyncServiceConfig = hardeningFor specsEntry // {
    Type = "oneshot";
    Restart = "no";
    TimeoutStartSec = "${toString (cfg.specs.sync.timeoutSecs + 60)}s";
    ExecStart = "${specsSyncScript}";
  };

  specsSyncService = lib.optionalAttrs (cfg.specs.enable && cfg.specs.sync.enable) {
    glue-specs-sync = {
      description = "Glue Specs scheduled sync";
      after = [
        "network-online.target"
        "glue-specs.service"
      ];
      wants = [
        "network-online.target"
        "glue-specs.service"
      ];
      serviceConfig = specsSyncServiceConfig;
    };
  };

  specsSyncTimer = lib.optionalAttrs (cfg.specs.enable && cfg.specs.sync.enable) {
    glue-specs-sync = {
      description = "Glue Specs scheduled sync timer";
      wantedBy = [ "timers.target" ];
      timerConfig = {
        OnCalendar = cfg.specs.sync.interval;
        Persistent = cfg.specs.sync.persistent;
        RandomizedDelaySec = cfg.specs.sync.randomizedDelaySec;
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

  meetingsMailScanScript = pkgs.writeShellScript "glue-meetings-mail-scan" ''
    set -euo pipefail
    ${pkgs.curl}/bin/curl --fail --silent --show-error --unix-socket ${lib.escapeShellArg cfg.meetingsSupervisor.internalListener} -X POST -H 'Content-Type: application/json' -d '{}' http://localhost/internal/v1/meetings/mail/scan
  '';

  meetingsMailScanServiceConfig =
    let
      hardening = lib.removeAttrs (hardeningFor meetingsSupervisorEntry) [
        "Environment"
        "EnvironmentFile"
      ];
    in
    hardening
    // {
      Type = "oneshot";
      Restart = "no";
      Environment = [ "HOME=${meetingsSupervisorEntry.stateDir}" ];
      ExecStart = "${meetingsMailScanScript}";
    };

  meetingsMailScanService =
    lib.optionalAttrs (cfg.meetingsSupervisor.enable && cfg.meetingsSupervisor.mailScan.enable)
      {
        glue-meetings-mail-scan = {
          description = "Glue Meetings supervisor central mail scan";
          after = [ "glue-meetings-supervisor.service" ];
          wants = [ "glue-meetings-supervisor.service" ];
          serviceConfig = meetingsMailScanServiceConfig;
        };
      };

  meetingsMailScanTimer =
    lib.optionalAttrs (cfg.meetingsSupervisor.enable && cfg.meetingsSupervisor.mailScan.enable)
      {
        glue-meetings-mail-scan = {
          description = "Glue Meetings supervisor central mail scan timer";
          wantedBy = [ "timers.target" ];
          timerConfig = {
            OnCalendar = cfg.meetingsSupervisor.mailScan.interval;
            Persistent = cfg.meetingsSupervisor.mailScan.persistent;
            RandomizedDelaySec = cfg.meetingsSupervisor.mailScan.randomizedDelaySec;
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
        lib.optional
          (
            cfg.enable
            && cfg.stats.enable
            && cfg.stats.fetch.enable
            && cfg.stats.extraEnvironmentFile == null
            && !(cfg.stats.extraEnvironment ? GPPSTATS_USER)
            && !(cfg.stats.extraEnvironment ? GPPSTATS_PASSWORD)
          )
          "services.glue.stats.fetch: enabled without Stats portal credentials in stats.extraEnvironmentFile (`GPPSTATS_USER`/`GPPSTATS_PASSWORD`); fetch operations fail closed until the Stats role environment supplies them."
        ++
          lib.optional
            (
              cfg.enable
              && cfg.specs.sync.enable
              && cfg.specs.extraEnvironmentFile == null
              && !(cfg.specs.extraEnvironment ? SPEC_DOWNLOADER)
            )
            "services.glue.specs.sync: enabled without SPEC_DOWNLOADER in specs.extraEnvironment or specs.extraEnvironmentFile; sync endpoint returns no_downloader until configured."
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
        // specsSyncService
        // statsFetchService
        // meetingsMailScanService;

      systemd.timers = dailyTimer // specsSyncTimer // statsFetchTimer // meetingsMailScanTimer;
    })
  ];
}
