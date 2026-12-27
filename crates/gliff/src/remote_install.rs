//! Offer to install gliff on a machine that does not have it.
//!
//! The work happens on the remote, over the same ssh the session uses: a
//! script read from stdin by `python3`, so no host or path is ever part of a
//! remote shell command. It installs the signed Omarchy package for the user
//! only; a system-wide install stays the user's own `sudo pacman -S gliff`.
//!
//! A machine whose gliff-server is too old to be controlled is offered this
//! computer's own, which is what has the feature when no package does yet.
//! For a machine of another architecture that is the server kept for it in
//! `gliff/servers/<arch>/` under the user's data directory.

use adw::prelude::*;
use gtk::{gio, glib};
use gtk4 as gtk;
use libadwaita as adw;
use serde::Deserialize;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

const SCRIPT: &str = include_str!("remote_install.py");
/// Downloading and checking a few megabytes on a slow link.
const TIMEOUT: Duration = Duration::from_secs(180);
/// Asking a machine what its gliff-server can do.
const PROBE_TIMEOUT: Duration = Duration::from_secs(10);
/// Best-effort cleanup of a temporary upload on the remote host.
const CLEANUP_TIMEOUT: Duration = Duration::from_secs(5);
/// Prefix for temporary server uploads in `~/.local/bin/` on the remote host.
const UPLOAD_PREFIX: &str = ".gliff-server.upload";
/// Runs on the remote machine via `sh -c`. Must contain no `'` or `\` so
/// POSIX shells and `fish` pass the exact same script to `sh`.
const UPLOAD_SCRIPT: &str = r#"dest="$HOME/.local/bin/$1"; clean() { rm -f "$dest"; exit 1; }; trap clean HUP INT TERM; mkdir -p "$HOME/.local/bin" && (umask 077 && set -C && cat > "$dest") && [ "$(wc -c < "$dest")" -eq "$2" ] || clean"#;
const REMOVE_UPLOAD_SCRIPT: &str = r#"rm -f "$HOME/.local/bin/$1""#;
/// Where the script puts gliff-server, as a command for the remote shell:
/// the one to run when another comes first on that machine's PATH.
pub const USER_SERVER: &str = "~/.local/bin/gliff-server";

fn upload_remote_command(
    script: &'static str,
    upload_name: &str,
    extra: Option<&str>,
) -> Vec<String> {
    let mut cmd = vec![
        "sh".into(),
        "-c".into(),
        format!("'{script}'"),
        "gliff".into(),
        upload_name.into(),
    ];
    if let Some(arg) = extra {
        cmd.push(arg.into());
    }
    cmd
}

async fn remove_upload(host: &str, upload_name: &str) {
    let remote = upload_remote_command(REMOVE_UPLOAD_SCRIPT, upload_name, None);
    let remote_refs: Vec<&str> = remote.iter().map(String::as_str).collect();
    let ssh_args = ["-o".to_string(), "ConnectTimeout=5".to_string()];
    let argv = ssh_argv(host, &ssh_args, &remote_refs);
    let argv: Vec<&std::ffi::OsStr> = argv.iter().map(|a| a.as_ref()).collect();
    let Ok(process) = gio::Subprocess::newv(&argv, gio::SubprocessFlags::STDERR_SILENCE) else {
        return;
    };
    if glib::future_with_timeout(CLEANUP_TIMEOUT, process.wait_future())
        .await
        .is_err()
    {
        process.force_exit();
    }
}

fn probe_supports_control(exit_status: Option<i32>, stdout: &str) -> Option<bool> {
    match exit_status {
        None | Some(255) => None,
        Some(0) => Some(stdout.contains("--control")),
        Some(_) => Some(false),
    }
}

fn unique_upload_name() -> String {
    static SEQ: AtomicU64 = AtomicU64::new(0);
    let seq = SEQ.fetch_add(1, Ordering::Relaxed);
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_nanos());
    format!("{UPLOAD_PREFIX}.{}.{seq}.{nanos}", std::process::id())
}

/// What the remote script reports, as one JSON line.
#[derive(Debug, Deserialize, PartialEq)]
struct Reply {
    ok: bool,
    #[serde(default)]
    status: String,
    #[serde(default)]
    version: String,
    #[serde(default)]
    message: String,
    #[serde(default)]
    on_path: Option<bool>,
}

#[derive(Debug, PartialEq)]
pub enum Outcome {
    /// gliff-server is on the remote PATH now, or already was.
    Ready(String),
    /// gliff-server was installed at [`USER_SERVER`], but `gliff-server`
    /// over ssh on that machine is still another one, or none: an older
    /// package comes first on its PATH, or `~/.local/bin` is not on it.
    Shadowed(String),
    Failed(String),
}

/// Ask whether to install gliff on `host`; `true` if the user agreed.
pub async fn confirm(window: &impl IsA<gtk::Widget>, host: &str) -> bool {
    let dialog = adw::AlertDialog::new(
        Some(&format!("gliff is not installed on {host}")),
        Some(
            "gliff can install it for your user on that machine. It downloads the \
             official Omarchy package, checks its signature with that machine's \
             pacman keyring, and copies it to ~/.local. No password or sudo is needed.\n\n\
             To install it for all users instead, run on that machine:\n\
             sudo pacman -S gliff",
        ),
    );
    dialog.add_responses(&[("cancel", "Cancel"), ("install", "Install for This User")]);
    dialog.set_response_appearance("install", adw::ResponseAppearance::Suggested);
    dialog.set_default_response(Some("install"));
    dialog.set_close_response("cancel");
    dialog.choose_future(Some(window)).await == "install"
}

/// Ask whether to replace the too old gliff-server on `host` with this
/// computer's; `true` if the user agreed.
pub async fn confirm_update(window: &impl IsA<gtk::Widget>, host: &str) -> bool {
    let dialog = adw::AlertDialog::new(
        Some(&format!("{host} runs an incompatible version of gliff")),
        Some(
            "Its gliff-server is too old to be controlled from here. gliff can install \
             this computer's version for your user on that machine, in ~/.local/bin. \
             No password or sudo is needed, and connecting to it keeps working.",
        ),
    );
    dialog.add_responses(&[("cancel", "Cancel"), ("install", "Install This Version")]);
    dialog.set_response_appearance("install", adw::ResponseAppearance::Suggested);
    dialog.set_default_response(Some("install"));
    dialog.set_close_response("cancel");
    dialog.choose_future(Some(window)).await == "install"
}

/// Whether `server_bin` on `host` can be controlled, or `None` when the
/// machine did not say, which the connection itself will then report.
pub async fn supports_control(host: &str, server_bin: &str) -> Option<bool> {
    let command = format!("{server_bin} --help");
    let argv = ssh_argv(host, &[], &[&command]);
    let argv: Vec<&std::ffi::OsStr> = argv.iter().map(|a| a.as_ref()).collect();
    let process = gio::Subprocess::newv(
        &argv,
        gio::SubprocessFlags::STDOUT_PIPE | gio::SubprocessFlags::STDERR_SILENCE,
    )
    .ok()?;
    let output = glib::future_with_timeout(PROBE_TIMEOUT, process.communicate_utf8_future(None));
    let Ok(Ok((stdout, _))) = output.await else {
        process.force_exit();
        return None;
    };
    let status = process.has_exited().then(|| process.exit_status());
    probe_supports_control(status, stdout.as_deref().unwrap_or(""))
}

/// Run the installer on `host` with the session's extra ssh options.
pub async fn install(host: &str, ssh_args: &[String]) -> Outcome {
    run_script(host, ssh_args, &[]).await
}

/// Copy this computer's gliff-server to `host`, where the script checks that
/// it runs before it replaces the old one.
pub async fn update_server(host: &str) -> Outcome {
    let arch = match machine_arch(host).await {
        Ok(arch) => arch,
        Err(why) => return Outcome::Failed(why),
    };
    let server = match local_server(&arch) {
        Ok(server) => server,
        Err(why) => return Outcome::Failed(why),
    };
    let size = match std::fs::metadata(&server) {
        Ok(meta) => meta.len().to_string(),
        Err(e) => return Outcome::Failed(format!("Cannot read {}: {e}", server.display())),
    };
    let upload_name = unique_upload_name();
    let remote = upload_remote_command(UPLOAD_SCRIPT, &upload_name, Some(&size));
    let remote_refs: Vec<&str> = remote.iter().map(String::as_str).collect();
    let argv = ssh_argv(host, &[], &remote_refs);
    let argv: Vec<&std::ffi::OsStr> = argv.iter().map(|a| a.as_ref()).collect();
    let launcher = gio::SubprocessLauncher::new(gio::SubprocessFlags::STDERR_PIPE);
    launcher.set_stdin_file_path(Some(&server));
    let process = match launcher.spawn(&argv) {
        Ok(p) => p,
        Err(e) => return Outcome::Failed(format!("Cannot run ssh: {e}")),
    };
    let output = glib::future_with_timeout(TIMEOUT, process.communicate_utf8_future(None)).await;
    match output {
        Ok(Ok((_, stderr))) if !process.is_successful() => {
            remove_upload(host, &upload_name).await;
            let stderr = stderr.as_deref().unwrap_or("");
            let why = stderr.lines().rev().find(|l| !l.trim().is_empty());
            return Outcome::Failed(why.unwrap_or("The upload failed").trim().to_string());
        }
        Ok(Ok(_)) => {}
        Ok(Err(e)) => {
            remove_upload(host, &upload_name).await;
            return Outcome::Failed(format!("ssh failed: {e}"));
        }
        Err(_) => {
            process.force_exit();
            remove_upload(host, &upload_name).await;
            return Outcome::Failed("The upload timed out".into());
        }
    }
    let outcome = run_script(host, &[], &[&size, &upload_name]).await;
    if matches!(outcome, Outcome::Failed(_)) {
        remove_upload(host, &upload_name).await;
    }
    outcome
}

/// What `uname -m` says on `host`.
async fn machine_arch(host: &str) -> Result<String, String> {
    let argv = ssh_argv(host, &[], &["uname -m"]);
    let argv: Vec<&std::ffi::OsStr> = argv.iter().map(|a| a.as_ref()).collect();
    let process = gio::Subprocess::newv(
        &argv,
        gio::SubprocessFlags::STDOUT_PIPE | gio::SubprocessFlags::STDERR_SILENCE,
    )
    .map_err(|e| format!("Cannot run ssh: {e}"))?;
    let output = glib::future_with_timeout(PROBE_TIMEOUT, process.communicate_utf8_future(None));
    let Ok(Ok((stdout, _))) = output.await else {
        process.force_exit();
        return Err("That machine did not say what it runs on".into());
    };
    let stdout = stdout.as_deref().unwrap_or("");
    stdout
        .lines()
        .last()
        .filter(|_| process.is_successful())
        .map(|arch| arch.trim().to_string())
        .filter(|arch| !arch.is_empty())
        .ok_or_else(|| "That machine did not say what it runs on".into())
}

/// A gliff-server that runs on `arch`: the one beside this program or on
/// PATH for this computer's own, otherwise the one kept for that architecture.
fn local_server(arch: &str) -> Result<PathBuf, String> {
    if arch != std::env::consts::ARCH {
        let kept = glib::user_data_dir()
            .join("gliff/servers")
            .join(arch)
            .join("gliff-server");
        return if kept.is_file() {
            Ok(kept)
        } else {
            Err(format!(
                "That machine is {arch} and this computer is {}: this computer has no \
                 gliff-server for it. Keep one at {}",
                std::env::consts::ARCH,
                kept.display()
            ))
        };
    }
    let beside = std::env::current_exe()
        .ok()
        .map(|exe| exe.with_file_name("gliff-server"))
        .filter(|path| path.is_file());
    let on_path = || {
        std::env::split_paths(&std::env::var_os("PATH")?)
            .map(|dir| dir.join("gliff-server"))
            .find(|path| path.is_file())
    };
    beside
        .or_else(on_path)
        .ok_or_else(|| "gliff-server was not found on this computer".to_string())
}

fn ssh_argv(host: &str, ssh_args: &[String], command: &[&str]) -> Vec<std::ffi::OsString> {
    let mut argv: Vec<std::ffi::OsString> = ["ssh", "-T", "-o", "BatchMode=yes"]
        .iter()
        .map(Into::into)
        .collect();
    argv.extend(ssh_args.iter().map(Into::into));
    argv.extend(["--", host].iter().map(Into::into));
    argv.extend(command.iter().map(Into::into));
    argv
}

/// Run the script on `host`, with `args` after it.
async fn run_script(host: &str, ssh_args: &[String], args: &[&str]) -> Outcome {
    let mut command = vec!["python3", "-I", "-"];
    command.extend(args);
    let argv = ssh_argv(host, ssh_args, &command);
    let argv: Vec<&std::ffi::OsStr> = argv.iter().map(|a| a.as_ref()).collect();
    let process = match gio::Subprocess::newv(
        &argv,
        gio::SubprocessFlags::STDIN_PIPE
            | gio::SubprocessFlags::STDOUT_PIPE
            | gio::SubprocessFlags::STDERR_PIPE,
    ) {
        Ok(p) => p,
        Err(e) => return Outcome::Failed(format!("Cannot run ssh: {e}")),
    };
    let output = glib::future_with_timeout(
        TIMEOUT,
        process.communicate_utf8_future(Some(SCRIPT.to_string())),
    )
    .await;
    let (stdout, stderr) = match output {
        Ok(Ok((stdout, stderr))) => (stdout, stderr),
        Ok(Err(e)) => return Outcome::Failed(format!("ssh failed: {e}")),
        Err(_) => {
            process.force_exit();
            return Outcome::Failed("The installation timed out".into());
        }
    };
    outcome(
        stdout.as_deref().unwrap_or(""),
        stderr.as_deref().unwrap_or(""),
    )
}

fn outcome(stdout: &str, stderr: &str) -> Outcome {
    let reply = stdout
        .lines()
        .rev()
        .find_map(|line| serde_json::from_str::<Reply>(line).ok());
    let Some(reply) = reply else {
        // No python3, or ssh itself failed: its last line says why.
        let why = stderr.lines().rev().find(|l| !l.trim().is_empty());
        return Outcome::Failed(match why {
            Some(line) if line.contains("python3") => {
                "python3 is missing on that machine".to_string()
            }
            Some(line) => line.trim().to_string(),
            None => "The installer gave no answer".to_string(),
        });
    };
    match reply {
        Reply {
            ok: false, message, ..
        } => Outcome::Failed(message),
        Reply {
            on_path: Some(false),
            ..
        } => Outcome::Shadowed(
            "gliff was installed in ~/.local/bin, but over ssh that machine runs \
             another gliff-server, or none: its PATH puts another first, or \
             leaves ~/.local/bin out"
                .into(),
        ),
        Reply {
            status, version, ..
        } if status == "installed" => Outcome::Ready(format!("Installed gliff {version}")),
        _ => Outcome::Ready("gliff is already installed".into()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;
    use std::process::{Command, Stdio};

    /// The script's answer to adopting `upload`, with `home` as its home
    /// and `first` before `~/.local/bin` on PATH, or alone on it.
    fn adopt(
        home: &std::path::Path,
        upload: &str,
        first: &[&std::path::Path],
        with_bin: bool,
    ) -> Outcome {
        let bin = home.join(".local/bin");
        std::fs::create_dir_all(&bin).unwrap();
        let upload_name = unique_upload_name();
        let uploaded = bin.join(&upload_name);
        std::fs::write(&uploaded, upload).unwrap();
        let dirs = first.iter().map(|p| p.to_path_buf());
        let path = std::env::join_paths(dirs.chain(with_bin.then_some(bin))).unwrap();
        // Found before PATH is narrowed to the test's directories.
        let python = std::env::split_paths(&std::env::var_os("PATH").unwrap())
            .map(|dir| dir.join("python3"))
            .find(|p| p.is_file())
            .expect("python3 on PATH");
        let mut python = Command::new(python)
            .args(["-I", "-", &upload.len().to_string(), &upload_name])
            .env("HOME", home)
            .env("PATH", path)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()
            .unwrap();
        python
            .stdin
            .take()
            .unwrap()
            .write_all(SCRIPT.as_bytes())
            .unwrap();
        let output = python.wait_with_output().unwrap();
        assert!(!uploaded.exists(), "the upload is cleaned up");
        outcome(&String::from_utf8_lossy(&output.stdout), "")
    }

    #[test]
    fn concurrent_adopts_do_not_clobber_each_other() {
        let home = std::env::temp_dir().join(format!("gliff-adopt-race-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&home);
        let a = "#!/bin/sh\necho --control; echo gliff-server 9.1\n";
        let b = "#!/bin/sh\necho --control; echo gliff-server 9.2\n";
        let (o1, o2) = std::thread::scope(|s| {
            let h1 = s.spawn(|| adopt(&home, a, &[], true));
            let h2 = s.spawn(|| adopt(&home, b, &[], true));
            (h1.join().unwrap(), h2.join().unwrap())
        });
        assert!(matches!(o1, Outcome::Ready(_)), "{o1:?}");
        assert!(matches!(o2, Outcome::Ready(_)), "{o2:?}");
        let installed = std::fs::read_to_string(home.join(".local/bin/gliff-server")).unwrap();
        assert!(installed == a || installed == b, "{installed:?}");
        std::fs::remove_dir_all(&home).unwrap();
    }

    #[test]
    fn a_new_server_replaces_only_what_gliff_installed() {
        let home = std::env::temp_dir().join(format!("gliff-adopt-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&home);
        let server = home.join(".local/bin/gliff-server");
        let good = "#!/bin/sh\necho --control; echo gliff-server 9.9\n";

        // An upload that cannot run changes nothing.
        let broken = "#!/nonexistent/interpreter\n";
        assert!(matches!(
            adopt(&home, broken, &[], true),
            Outcome::Failed(_)
        ));
        assert!(!server.exists());
        // Without the feature it is no better than what is there.
        let old = "#!/bin/sh\necho gliff-server 0.1\n";
        assert!(matches!(adopt(&home, old, &[], true), Outcome::Failed(_)));
        assert!(!server.exists());

        assert_eq!(
            adopt(&home, good, &[], true),
            Outcome::Ready("Installed gliff 9.9".into())
        );
        assert_eq!(std::fs::read_to_string(&server).unwrap(), good);
        // gliff put that one there, so it may replace it.
        let newer = "#!/bin/sh\necho --control; echo gliff-server 10\n";
        assert!(matches!(adopt(&home, newer, &[], true), Outcome::Ready(_)));
        assert_eq!(std::fs::read_to_string(&server).unwrap(), newer);
        // The user's own is left alone.
        std::fs::write(&server, "mine").unwrap();
        assert!(matches!(adopt(&home, good, &[], true), Outcome::Failed(_)));
        assert_eq!(std::fs::read_to_string(&server).unwrap(), "mine");
        std::fs::remove_dir_all(&home).unwrap();
    }

    #[test]
    fn a_package_first_on_path_hides_the_installed_server() {
        let home = std::env::temp_dir().join(format!("gliff-shadow-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&home);
        let system = home.join("usr/bin");
        std::fs::create_dir_all(&system).unwrap();
        let old = "#!/bin/sh\necho gliff-server 0.1\n";
        std::fs::write(system.join("gliff-server"), old).unwrap();
        std::fs::set_permissions(
            system.join("gliff-server"),
            std::os::unix::fs::PermissionsExt::from_mode(0o755),
        )
        .unwrap();
        let good = "#!/bin/sh\necho --control; echo gliff-server 9.9\n";
        let outcome = adopt(&home, good, &[&system], true);
        assert!(matches!(outcome, Outcome::Shadowed(_)), "{outcome:?}");
        // It is installed all the same, for the user install path to run.
        let server = home.join(".local/bin/gliff-server");
        assert_eq!(std::fs::read_to_string(&server).unwrap(), good);
        // A PATH without ~/.local/bin at all says the same.
        let outcome = adopt(&home, good, &[&system], false);
        assert!(matches!(outcome, Outcome::Shadowed(_)), "{outcome:?}");
        std::fs::remove_dir_all(&home).unwrap();
    }

    #[test]
    fn another_architecture_needs_a_server_of_its_own() {
        let why = local_server("no-such-arch").unwrap_err();
        assert!(why.contains("no-such-arch"), "{why}");
        assert!(
            why.contains("gliff/servers/no-such-arch/gliff-server"),
            "{why}"
        );
    }

    #[test]
    fn replies_map_to_outcomes() {
        let installed = r#"{"ok":true,"status":"installed","version":"0.4.1-1","path":"/h/.local/bin/gliff-server","on_path":true}"#;
        assert_eq!(
            outcome(installed, ""),
            Outcome::Ready("Installed gliff 0.4.1-1".into())
        );
        assert_eq!(
            outcome(
                r#"{"ok":true,"status":"present","path":"/usr/bin/gliff-server"}"#,
                ""
            ),
            Outcome::Ready("gliff is already installed".into())
        );
        let refused =
            r#"{"ok":false,"code":"hyprland","message":"gliff needs Hyprland on that machine"}"#;
        assert_eq!(
            outcome(refused, ""),
            Outcome::Failed("gliff needs Hyprland on that machine".into())
        );
        let off_path = r#"{"ok":true,"status":"installed","version":"1","on_path":false}"#;
        assert!(matches!(outcome(off_path, ""), Outcome::Shadowed(_)));
    }

    #[test]
    fn without_a_reply_the_ssh_error_is_shown() {
        assert_eq!(
            outcome("", "bash: line 1: python3: command not found\n"),
            Outcome::Failed("python3 is missing on that machine".into())
        );
        assert_eq!(
            outcome(
                "motd\n",
                "ssh: connect to host h port 22: No route to host\n"
            ),
            Outcome::Failed("ssh: connect to host h port 22: No route to host".into())
        );
    }

    #[test]
    fn upload_scripts_hold_no_quotes_or_backslashes() {
        assert!(!UPLOAD_SCRIPT.contains(['\'', '\\']));
        assert!(!REMOVE_UPLOAD_SCRIPT.contains(['\'', '\\']));
    }

    #[test]
    fn upload_script_keeps_complete_file_and_removes_truncated_or_colliding_ones() {
        use std::os::unix::fs::PermissionsExt;

        let home = std::env::temp_dir().join(format!("gliff upload test {}", std::process::id()));
        let _ = std::fs::remove_dir_all(&home);
        std::fs::create_dir_all(&home).unwrap();
        let name = ".gliff-server.upload.test";
        let dest = home.join(".local/bin").join(name);

        // Complete upload succeeds with mode 0600 and exact bytes.
        let mut child = Command::new("/bin/sh")
            .args(["-c", UPLOAD_SCRIPT, "gliff", name, "5"])
            .env("HOME", &home)
            .stdin(Stdio::piped())
            .spawn()
            .unwrap();
        child.stdin.take().unwrap().write_all(b"hello").unwrap();
        assert!(child.wait().unwrap().success());
        assert_eq!(std::fs::read(&dest).unwrap(), b"hello");
        assert_eq!(
            std::fs::metadata(&dest).unwrap().permissions().mode() & 0o777,
            0o600
        );

        // Cleanup script removes it and succeeds even when already absent.
        assert!(Command::new("/bin/sh")
            .args(["-c", REMOVE_UPLOAD_SCRIPT, "gliff", name])
            .env("HOME", &home)
            .status()
            .unwrap()
            .success());
        assert!(!dest.exists());
        assert!(Command::new("/bin/sh")
            .args(["-c", REMOVE_UPLOAD_SCRIPT, "gliff", name])
            .env("HOME", &home)
            .status()
            .unwrap()
            .success());

        // Short stdin (simulating SSH timeout EOF) fails and self-deletes.
        let mut short = Command::new("/bin/sh")
            .args(["-c", UPLOAD_SCRIPT, "gliff", name, "10"])
            .env("HOME", &home)
            .stdin(Stdio::piped())
            .spawn()
            .unwrap();
        short.stdin.take().unwrap().write_all(b"hi").unwrap();
        assert!(!short.wait().unwrap().success());
        assert!(!dest.exists(), "truncated upload must be removed");

        // Pre-existing symlink is refused and removed without touching target.
        let target = home.join("keep.txt");
        std::fs::write(&target, "untouched").unwrap();
        std::os::unix::fs::symlink(&target, &dest).unwrap();
        let mut sym = Command::new("/bin/sh")
            .args(["-c", UPLOAD_SCRIPT, "gliff", name, "5"])
            .env("HOME", &home)
            .stdin(Stdio::piped())
            .spawn()
            .unwrap();
        // The script refuses without reading, so it may be gone already.
        if let Err(e) = sym.stdin.take().unwrap().write_all(b"hello") {
            assert_eq!(e.kind(), std::io::ErrorKind::BrokenPipe, "{e}");
        }
        assert!(!sym.wait().unwrap().success());
        assert!(!dest.exists());
        assert_eq!(std::fs::read_to_string(&target).unwrap(), "untouched");

        std::fs::remove_dir_all(&home).unwrap();
    }

    #[test]
    fn probe_distinguishes_ssh_failure_from_missing_or_old_server() {
        assert_eq!(probe_supports_control(None, "--control"), None);
        assert_eq!(probe_supports_control(Some(255), "--control"), None);
        assert_eq!(probe_supports_control(Some(127), ""), Some(false));
        assert_eq!(probe_supports_control(Some(126), ""), Some(false));
        assert_eq!(probe_supports_control(Some(2), ""), Some(false));
        assert_eq!(
            probe_supports_control(Some(0), "Usage: gliff-server"),
            Some(false)
        );
        assert_eq!(
            probe_supports_control(Some(0), "Usage: gliff-server --control"),
            Some(true)
        );
    }

    #[test]
    fn interrupted_install_preserves_pending_hashes_across_failed_retries() {
        let home = std::env::temp_dir().join(format!("gliff-pending-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&home);
        std::fs::create_dir_all(&home).unwrap();
        let driver = r##"
import hashlib, json, os, pathlib, sys, types

mod = types.ModuleType("ri")
exec(sys.stdin.read(), mod.__dict__)

home = pathlib.Path(os.environ["HOME"])
staged = home / "staged"
for src, body in [
    ("usr/bin/gliff", b"gliff-v2"),
    ("usr/share/applications/gliff.desktop", b"[Desktop Entry]\nExec=gliff\n"),
    ("usr/share/icons/hicolor/scalable/apps/gliff.svg", b"<svg/>"),
    ("usr/bin/gliff-server", b"#!/bin/sh\necho --control; echo gliff-server 2.0\n"),
]:
    p = staged / src
    p.parent.mkdir(parents=True, exist_ok=True)
    p.write_bytes(body)

# Seed interrupted v1 install: gliff in files, desktop only in pending, plus a stale extra pending entry.
(home / ".local/bin").mkdir(parents=True, exist_ok=True)
(home / ".local/share/applications").mkdir(parents=True, exist_ok=True)
(home / ".local/bin/gliff").write_bytes(b"gliff-v1")
(home / ".local/share/applications/gliff.desktop").write_bytes(b"desktop-v1")
(home / ".local/share/old-extra").write_bytes(b"extra-v1")
mod.write_manifest({
    "version": "1.0",
    "complete": False,
    "files": {".local/bin/gliff": hashlib.sha256(b"gliff-v1").hexdigest()},
    "pending": {
        ".local/share/applications/gliff.desktop": hashlib.sha256(b"desktop-v1").hexdigest(),
        ".local/share/old-extra": hashlib.sha256(b"extra-v1").hexdigest(),
        ".local/share/never-written": hashlib.sha256(b"nope").hexdigest(),
    },
})

# Attempt 2 fails while writing the first file (before reaching gliff.desktop).
orig_write_atomic = mod.write_atomic
def fail_on_gliff(target, data, mode):
    if target.name == "gliff":
        raise OSError("disk full")
    return orig_write_atomic(target, data, mode)
mod.write_atomic = fail_on_gliff
try:
    mod.install(staged, "2.0")
    raise AssertionError("expected Refused")
except mod.Refused as e:
    assert e.code == "write", e.code

# Attempt 3 fails on gliff.desktop before os.replace (different v2 hash).
def fail_on_desktop(target, data, mode):
    if target.name == "gliff.desktop":
        raise OSError("interrupted")
    return orig_write_atomic(target, data, mode)
mod.write_atomic = fail_on_desktop
try:
    mod.install(staged, "2.0")
    raise AssertionError("expected Refused")
except mod.Refused as e:
    assert e.code == "write", e.code

# Attempt 4 succeeds without false conflict, promotes old-extra, drops never-written.
mod.write_atomic = orig_write_atomic
mod.install(staged, "2.0")
m = mod.read_manifest()
assert m["complete"] is True, m
assert "pending" not in m, m
assert ".local/share/old-extra" in m["files"], m
assert ".local/share/never-written" not in m["files"], m
"##;
        let mut child = Command::new("python3")
            .args(["-I", "-c", driver])
            .env("HOME", &home)
            .stdin(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        child
            .stdin
            .take()
            .unwrap()
            .write_all(SCRIPT.as_bytes())
            .unwrap();
        let out = child.wait_with_output().unwrap();
        assert!(
            out.status.success(),
            "python test failed: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        std::fs::remove_dir_all(&home).unwrap();
    }
}
