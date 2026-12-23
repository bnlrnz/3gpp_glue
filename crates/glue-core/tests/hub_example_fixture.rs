//! Validates the synthetic Hub example configuration fixture (`HUB-10`).
//!
//! The fixture under `fixtures/hub/example-hub.toml` is documentation/demo
//! input only: this test parses and validates it with the same
//! `Config::from_toml_str` path used by real role configs, and pins the
//! demonstrated sections/counts. No runtime services, sockets, secrets or
//! network are used; referenced secret files are never opened here.

use std::collections::BTreeSet;
use std::path::PathBuf;

use glue_core::config::{
    Config, HubActionType, HubJobOperation, HubJobType, HubScasOperation, HubSchedule,
    HubSpecsOperation, ListenerSpec, Role, SecretRef,
};

const EXAMPLE_HUB: &str = include_str!("../../../fixtures/hub/example-hub.toml");

#[test]
fn example_hub_toml_validates_and_demonstrates_all_hub_sections() {
    let config =
        Config::from_toml_str(EXAMPLE_HUB).expect("synthetic example Hub config validates");

    assert_eq!(config.role, Role::Hub);
    assert_eq!(config.state_dir, PathBuf::from("/var/lib/glue/hub"));
    assert_eq!(
        config.public_listener,
        Some(ListenerSpec::Unix(PathBuf::from(
            "/run/glue/hub/public.sock"
        )))
    );
    assert_eq!(
        config.internal_listener,
        PathBuf::from("/run/glue/hub/internal.sock")
    );

    let auth = config.auth.as_ref().expect("auth section");
    assert_eq!(
        auth.operator_credential,
        SecretRef::File {
            file: PathBuf::from("/run/secrets/glue-hub-token"),
        }
    );
    assert!(auth.secure_cookie);
    assert_eq!(auth.cookie_name, "glue_session");

    let hub = config.hub.as_ref().expect("hub section");

    assert_eq!(
        hub.scas_public_url.as_deref(),
        Some("https://scas.example.test")
    );
    assert_eq!(
        hub.mirko_public_url.as_deref(),
        Some("https://mirko.example.test")
    );

    let peer_names: BTreeSet<&str> = hub.peers.keys().map(String::as_str).collect();
    assert_eq!(
        peer_names,
        BTreeSet::from(["sa3", "scas", "specs", "stats", "supervisor"])
    );
    assert!(hub
        .peers
        .values()
        .all(|path| path.is_absolute() && path.to_string_lossy().starts_with("/run/glue/")));

    assert_eq!(hub.meeting_windows.len(), 2);
    let first_window = &hub.meeting_windows[0];
    assert!(!first_window.label.trim().is_empty());
    assert!(first_window.label.contains("synthetic"));
    assert!(first_window.end_day_inclusive);
    assert!(!hub.meeting_windows[1].label.trim().is_empty());
    assert!(hub.meeting_windows[1].end_day_inclusive);

    assert_eq!(hub.apps.len(), 4);
    for app in &hub.apps {
        assert!(!app.name.trim().is_empty());
        assert!(!app.url.trim().is_empty());
        assert!(!app.description.trim().is_empty());
        assert!(!app.category.trim().is_empty());
        assert!(!app.icon.trim().is_empty());
        assert!(!app.icon.starts_with('/'));
        assert!(!app.icon.contains(".."));
    }
    assert!(hub.apps.iter().any(|app| app.url.starts_with("https://")));
    assert!(hub.apps.iter().any(|app| app.url.starts_with('/')));
    assert!(hub
        .apps
        .iter()
        .any(|app| app.health_url.is_some() && app.status_url.is_some()));
    assert!(hub
        .apps
        .iter()
        .any(|app| app.health_url.is_none() && app.status_url.is_none()));

    assert!(!hub.watchlist.specs.is_empty());
    assert!(!hub.watchlist.scas.is_empty());
    assert!(!hub.watchlist.kinds.is_empty());

    let notify = &hub.notify;
    assert!(!notify.enabled, "example notifications stay disabled");
    assert!(!notify.host.trim().is_empty());
    assert!(notify.port > 0);
    assert!(
        notify.starttls ^ notify.ssl,
        "TLS modes are mutually exclusive"
    );
    assert!(!notify.username.trim().is_empty());
    assert!(!notify.sender.trim().is_empty());
    assert!(!notify.recipients.is_empty());
    assert!(notify
        .recipients
        .iter()
        .all(|recipient| recipient.contains('@')));
    assert!(!notify.subject_prefix.trim().is_empty());
    assert_eq!(
        notify.password_file,
        Some(PathBuf::from("/run/secrets/glue-smtp-password"))
    );
    assert_eq!(notify.password_env.as_deref(), Some("HUB_SMTP_PASSWORD"));

    // The fixture documents only runtime secret references: no inline secret
    // field exists in the schema, and the fixture text must not add one.
    assert!(!EXAMPLE_HUB.contains("\npassword ="));
    assert!(!EXAMPLE_HUB.contains("password_value"));
    assert!(!EXAMPLE_HUB.contains("password_file = \"example"));
    let parsed = toml::from_str::<toml::Value>(EXAMPLE_HUB).expect("valid TOML value");
    let notify_table = parsed
        .get("hub")
        .and_then(|hub| hub.get("notify"))
        .and_then(toml::Value::as_table)
        .expect("notify table");
    assert!(!notify_table.contains_key("password"));
    assert!(!notify_table.contains_key("password_value"));
    assert!(notify_table.contains_key("password_file"));
    assert!(notify_table.contains_key("password_env"));

    assert_eq!(hub.jobs.len(), 4);
    let daily_job = hub.jobs.get("example_daily_report").expect("command job");
    assert_eq!(daily_job.kind, HubJobType::Command);
    assert_eq!(daily_job.schedule, HubSchedule::Daily);
    assert!(!daily_job.command.is_empty());
    assert!(daily_job.timeout > 0);

    let scas_daily = hub.jobs.get("scas_update").expect("daily scas job");
    assert_eq!(scas_daily.kind, HubJobType::Scas);
    assert_eq!(scas_daily.schedule, HubSchedule::Daily);
    assert_eq!(scas_daily.operation, Some(HubJobOperation::Update));
    assert_eq!(scas_daily.scas_operation(), HubScasOperation::Update);
    assert!(scas_daily.command.is_empty());
    assert!(scas_daily.run_etsi);
    assert_eq!(scas_daily.latest_only, Some(true));

    let scas_manual = hub.jobs.get("scas_ais_report").expect("manual scas job");
    assert_eq!(scas_manual.kind, HubJobType::Scas);
    assert_eq!(scas_manual.schedule, HubSchedule::Manual);
    assert_eq!(
        scas_manual.scas_operation(),
        HubScasOperation::AisReportUpdate
    );
    assert!(scas_manual.command.is_empty());
    assert!(scas_manual.refresh_verzeichnisse);

    let specs_fetch = hub.jobs.get("specs_fetch").expect("specs fetch job");
    assert_eq!(specs_fetch.kind, HubJobType::Specs);
    assert_eq!(specs_fetch.schedule, HubSchedule::Manual);
    assert_eq!(specs_fetch.operation, Some(HubJobOperation::Fetch));
    assert_eq!(specs_fetch.specs_operation(), HubSpecsOperation::Fetch);
    assert_eq!(
        specs_fetch.documents,
        vec!["33.128".to_owned(), "33.328".to_owned()]
    );
    assert_eq!(specs_fetch.purge, Some(true));
    assert_eq!(specs_fetch.prefer_pdf, Some(true));
    assert_eq!(specs_fetch.force, None);
    assert_eq!(specs_fetch.dry_run, Some(true));
    assert!(specs_fetch.command.is_empty());

    assert_eq!(hub.actions.len(), 3);
    let job_action = hub.actions.get("run_scas_update").expect("job action");
    assert_eq!(job_action.kind, HubActionType::Job);
    assert_eq!(job_action.job.as_deref(), Some("scas_update"));
    assert!(job_action.confirm);
    assert!(job_action.command.is_empty());

    let command_action = hub
        .actions
        .get("run_example_command")
        .expect("command action");
    assert_eq!(command_action.kind, HubActionType::Command);
    assert!(!command_action.command.is_empty());
    assert!(!command_action.confirm);
    assert!(command_action.job.is_none());

    let http_action = hub
        .actions
        .get("notify_example_webhook")
        .expect("http action");
    assert_eq!(http_action.kind, HubActionType::Http);
    assert!(http_action.url.starts_with("https://hooks.example.test/"));
    assert!(!http_action.method.is_empty());
    assert!(http_action
        .json
        .as_ref()
        .is_some_and(|value| value.is_object()));
    assert!(http_action.body.is_empty());
    assert!(!http_action.headers.is_empty());
    assert!(http_action.confirm);

    // The fixture is entirely fictional and must stay free of real-looking
    // secret material or non-example hostnames.
    assert!(EXAMPLE_HUB.contains("example.test"));
    assert!(!EXAMPLE_HUB.contains("Authorization"));
    assert!(!EXAMPLE_HUB.contains("Bearer "));
}
