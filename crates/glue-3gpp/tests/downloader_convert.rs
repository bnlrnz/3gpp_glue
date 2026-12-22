use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use glue_3gpp::downloader::{
    find_soffice_in_path, soffice_args, ConvertError, DocConverter, SofficeConverter,
};
use tempfile::tempdir;

fn shell_quote(path: &Path) -> String {
    let raw = path.to_string_lossy();
    format!("'{}'", raw.replace('\'', "'\\''"))
}

fn write_script(dir: &Path, name: &str, body: &str) -> PathBuf {
    let path = dir.join(name);
    fs::write(&path, format!("#!/bin/sh\nset -eu\n{body}\n")).unwrap();
    let mut permissions = fs::metadata(&path).unwrap().permissions();
    permissions.set_mode(0o755);
    fs::set_permissions(&path, permissions).unwrap();
    path
}

fn parse_outdir_doc() -> &'static str {
    r#"
outdir=""
prev=""
doc=""
for arg in "$@"; do
  if [ "$prev" = "--outdir" ]; then outdir="$arg"; fi
  prev="$arg"
  doc="$arg"
done
stem="${doc##*/}"
stem="${stem%.*}"
"#
}

fn with_arg_log(script: &str, log_path: &Path) -> String {
    format!(
        "printf '%s\\n' \"$@\" > {log}\n{parse}",
        log = shell_quote(log_path),
        parse = script
    )
}

fn profile_path_from_args(args: &[String]) -> PathBuf {
    let arg = args
        .iter()
        .find(|arg| arg.starts_with("-env:UserInstallation="))
        .expect("profile argument");
    let url = arg
        .strip_prefix("-env:UserInstallation=file://")
        .expect("file URL profile");
    PathBuf::from(url.trim_end_matches('/'))
}

fn process_alive(pid: u32) -> bool {
    let stat_path = format!("/proc/{pid}/stat");
    let Ok(contents) = fs::read_to_string(stat_path) else {
        return false;
    };
    let Some(after_name) = contents.rfind(')').map(|index| &contents[index + 1..]) else {
        return false;
    };
    let state = after_name.trim_start().chars().next();
    !matches!(state, None | Some('Z') | Some('X'))
}

#[test]
fn soffice_args_are_fixed_argv_with_private_profile() {
    let profile = Path::new("/tmp/.glue-soffice-profile-test");
    let out_dir = Path::new("/tmp/.glue-convert-test");
    let doc = Path::new("/tmp/33117-k20.docx");
    let args: Vec<String> = soffice_args(profile, out_dir, doc)
        .into_iter()
        .map(|arg| arg.to_string_lossy().into_owned())
        .collect();
    assert_eq!(
        args,
        [
            "--headless",
            "--norestore",
            "-env:UserInstallation=file:///tmp/.glue-soffice-profile-test/",
            "--convert-to",
            "pdf:writer_pdf_Export",
            "--outdir",
            "/tmp/.glue-convert-test",
            "/tmp/33117-k20.docx",
        ]
    );
}

#[test]
fn discover_in_path_finds_executable_soffice_only() {
    let temp = tempdir().unwrap();
    let non_exec_dir = temp.path().join("nonexec");
    let dir_entry_dir = temp.path().join("isdir");
    let good_dir = temp.path().join("bin");
    fs::create_dir_all(&non_exec_dir).unwrap();
    fs::create_dir_all(&dir_entry_dir).unwrap();
    fs::create_dir_all(&good_dir).unwrap();

    let non_exec = non_exec_dir.join("soffice");
    fs::write(&non_exec, b"#!/bin/sh\nexit 0\n").unwrap();
    fs::set_permissions(&non_exec, fs::Permissions::from_mode(0o644)).unwrap();
    fs::create_dir(dir_entry_dir.join("soffice")).unwrap();
    let good = write_script(&good_dir, "soffice", "exit 0");

    let path_var = std::env::join_paths([
        dir_entry_dir.as_os_str(),
        non_exec_dir.as_os_str(),
        good_dir.as_os_str(),
    ])
    .unwrap();
    assert_eq!(find_soffice_in_path(&path_var), Some(good.clone()));
    let converter = SofficeConverter::discover_in_path(&path_var).expect("discovered");
    assert_eq!(converter.soffice_path(), good.as_path());

    let missing_var =
        std::env::join_paths([dir_entry_dir.as_os_str(), non_exec_dir.as_os_str()]).unwrap();
    assert_eq!(find_soffice_in_path(&missing_var), None);
    assert!(SofficeConverter::discover_in_path(&missing_var).is_none());
}

#[test]
fn missing_or_non_executable_soffice_and_missing_source_are_typed_errors() {
    let temp = tempdir().unwrap();
    let doc = temp.path().join("33117-k20.docx");
    fs::write(&doc, b"doc").unwrap();

    let missing = SofficeConverter::new(temp.path().join("does-not-exist"));
    let error = missing.convert(&doc, Duration::from_secs(2)).unwrap_err();
    assert!(matches!(error, ConvertError::NotFound), "{error:?}");
    assert!(doc.exists());
    assert!(!temp.path().join("33117-k20.pdf").exists());

    let non_exec = temp.path().join("soffice-noexec");
    fs::write(&non_exec, b"#!/bin/sh\nexit 0\n").unwrap();
    fs::set_permissions(&non_exec, fs::Permissions::from_mode(0o644)).unwrap();
    let converter = SofficeConverter::new(&non_exec);
    let error = converter.convert(&doc, Duration::from_secs(2)).unwrap_err();
    assert!(
        matches!(error, ConvertError::NotExecutable { .. }),
        "{error:?}"
    );

    let absent_doc = temp.path().join("absent.docx");
    let error = converter
        .convert(&absent_doc, Duration::from_secs(2))
        .unwrap_err();
    assert!(
        matches!(error, ConvertError::SourceNotFound { .. }),
        "{error:?}"
    );
    assert!(!temp.path().read_dir().unwrap().any(|entry| entry
        .unwrap()
        .file_name()
        .to_string_lossy()
        .starts_with(".glue-convert-")));
}

#[test]
fn soffice_success_uses_fixed_argv_and_atomically_replaces_pdf() {
    let temp = tempdir().unwrap();
    let doc = temp.path().join("33117-k20.docx");
    fs::write(&doc, b"doc").unwrap();
    let final_pdf = temp.path().join("33117-k20.pdf");
    fs::write(&final_pdf, b"previous").unwrap();
    let args_log = temp.path().join("args.log");
    let body = with_arg_log(
        &format!(
            "{}\nprintf '%s\\n' '%PDF-1.4' 'new fake pdf' > \"$outdir/$stem.pdf\"",
            parse_outdir_doc()
        ),
        &args_log,
    );
    let script = write_script(temp.path(), "fake-soffice", &body);
    let converter = SofficeConverter::new(&script);

    let pdf = converter
        .convert(&doc, Duration::from_secs(5))
        .expect("conversion succeeds");
    assert_eq!(pdf, final_pdf);
    assert_eq!(fs::read(&final_pdf).unwrap(), b"%PDF-1.4\nnew fake pdf\n");
    assert!(
        doc.exists(),
        "converter must not delete the source document"
    );

    let args: Vec<String> = fs::read_to_string(&args_log)
        .unwrap()
        .lines()
        .map(str::to_string)
        .collect();
    assert_eq!(args[0], "--headless");
    assert_eq!(args[1], "--norestore");
    assert!(args[2].starts_with("-env:UserInstallation=file://"));
    assert!(args[2].contains(".glue-soffice-profile-"));
    assert_eq!(Path::new(&args[6]).parent(), Some(temp.path()));
    assert!(Path::new(&args[6])
        .file_name()
        .unwrap()
        .to_string_lossy()
        .starts_with(".glue-convert-"));
    assert_eq!(Path::new(&args[7]), doc.as_path());

    // Both temporary directories were cleaned up.
    assert!(!Path::new(&args[6]).exists());
    assert!(!profile_path_from_args(&args).exists());
    assert!(!temp.path().read_dir().unwrap().any(|entry| entry
        .unwrap()
        .file_name()
        .to_string_lossy()
        .starts_with(".glue-convert-")));
}

#[test]
fn soffice_failure_preserves_previous_pdf_and_reports_exit_stderr_and_cleans_up() {
    let temp = tempdir().unwrap();
    let doc = temp.path().join("33117-k20.docx");
    fs::write(&doc, b"doc").unwrap();
    let final_pdf = temp.path().join("33117-k20.pdf");
    fs::write(&final_pdf, b"previous").unwrap();
    let args_log = temp.path().join("args.log");
    let body = with_arg_log(
        &format!(
            "{}\nprintf 'truncated' > \"$outdir/$stem.pdf\"\nprintf 'boom line\\n' >&2\nexit 7",
            parse_outdir_doc()
        ),
        &args_log,
    );
    let script = write_script(temp.path(), "fake-soffice", &body);
    let converter = SofficeConverter::new(&script);

    let error = converter.convert(&doc, Duration::from_secs(5)).unwrap_err();
    match error {
        ConvertError::ExitStatus { reason, stderr } => {
            assert!(reason.contains("exit code 7"), "{reason}");
            assert!(stderr.contains("boom line"), "{stderr}");
        }
        other => panic!("unexpected error: {other:?}"),
    }
    assert_eq!(fs::read(&final_pdf).unwrap(), b"previous");
    assert!(doc.exists());

    let args: Vec<String> = fs::read_to_string(&args_log)
        .unwrap()
        .lines()
        .map(str::to_string)
        .collect();
    assert!(!Path::new(&args[6]).exists());
    assert!(!profile_path_from_args(&args).exists());
}

#[test]
fn soffice_missing_output_and_bounded_output_capture() {
    let temp = tempdir().unwrap();
    let doc = temp.path().join("33117-k20.docx");
    fs::write(&doc, b"doc").unwrap();
    let final_pdf = temp.path().join("33117-k20.pdf");

    let missing_script = write_script(temp.path(), "fake-missing", "exit 0");
    let error = SofficeConverter::new(&missing_script)
        .convert(&doc, Duration::from_secs(5))
        .unwrap_err();
    assert!(
        matches!(error, ConvertError::MissingOutput { .. }),
        "{error:?}"
    );
    assert!(!final_pdf.exists());

    fs::write(&final_pdf, b"previous").unwrap();
    let noisy_body = format!(
        "{}\ni=0\nwhile [ \"$i\" -lt 2000 ]; do echo \"stderr-line-$i\" >&2; i=$((i+1)); done\necho final-marker >&2\nexit 3",
        parse_outdir_doc()
    );
    let noisy_script = write_script(temp.path(), "fake-noisy", &noisy_body);
    let error = SofficeConverter::new(&noisy_script)
        .convert(&doc, Duration::from_secs(5))
        .unwrap_err();
    match error {
        ConvertError::ExitStatus { reason, stderr } => {
            assert!(reason.contains("exit code 3"), "{reason}");
            assert!(stderr.lines().count() <= 20, "{stderr}");
            assert!(stderr.ends_with("final-marker"), "{stderr}");
        }
        other => panic!("unexpected error: {other:?}"),
    }
    assert_eq!(fs::read(&final_pdf).unwrap(), b"previous");
}

#[test]
fn soffice_timeout_kills_process_group_reaps_and_cleans_up() {
    let temp = tempdir().unwrap();
    let doc = temp.path().join("33117-k20.docx");
    fs::write(&doc, b"doc").unwrap();
    let final_pdf = temp.path().join("33117-k20.pdf");
    fs::write(&final_pdf, b"previous").unwrap();
    let args_log = temp.path().join("args.log");
    let pid_log = temp.path().join("pids.log");

    let body = format!(
        "printf '%s\\n' \"$@\" > {args}\n{parse}\nprintf 'truncated' > \"$outdir/$stem.pdf\"\nprintf '%s\\n' \"$$\" > {pids}\nsleep 30 &\necho $! >> {pids}\nwait",
        args = shell_quote(&args_log),
        parse = parse_outdir_doc(),
        pids = shell_quote(&pid_log),
    );
    let script = write_script(temp.path(), "fake-soffice", &body);
    let converter = SofficeConverter::new(&script);

    let started = Instant::now();
    let error = converter
        .convert(&doc, Duration::from_millis(250))
        .unwrap_err();
    let elapsed = started.elapsed();
    assert!(matches!(error, ConvertError::Timeout { .. }), "{error:?}");
    assert!(
        elapsed < Duration::from_secs(3),
        "timeout took too long: {elapsed:?}"
    );

    assert_eq!(fs::read(&final_pdf).unwrap(), b"previous");
    assert!(doc.exists());

    let args: Vec<String> = fs::read_to_string(&args_log)
        .unwrap()
        .lines()
        .map(str::to_string)
        .collect();
    assert!(!Path::new(&args[6]).exists(), "temp output dir left behind");
    assert!(
        !profile_path_from_args(&args).exists(),
        "temp profile left behind"
    );

    let pids: Vec<u32> = fs::read_to_string(&pid_log)
        .unwrap()
        .lines()
        .map(|line| line.trim().parse().unwrap())
        .collect();
    assert_eq!(pids.len(), 2, "expected shell and sleep child pids");
    let deadline = Instant::now() + Duration::from_secs(2);
    while pids.iter().any(|pid| process_alive(*pid)) && Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(20));
    }
    for pid in pids {
        assert!(!process_alive(pid), "process {pid} survived timeout");
    }
    assert!(!temp.path().read_dir().unwrap().any(|entry| entry
        .unwrap()
        .file_name()
        .to_string_lossy()
        .starts_with(".glue-convert-")));
}

#[test]
fn converter_trait_is_object_safe_and_send_sync() {
    fn assert_send_sync<T: Send + Sync>() {}
    assert_send_sync::<SofficeConverter>();
    let _converter: Box<dyn DocConverter> = Box::new(SofficeConverter::new("soffice"));
}
