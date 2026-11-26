//! `jspf-sync daemon`: install `jspf-sync serve` as a systemd service on Linux.
//!
//! A system service (the default, needs root) goes in /etc/systemd/system and
//! runs as the user who ran `sudo`. A `--user` service goes in
//! ~/.config/systemd/user and runs under that user's systemd instance. Either
//! way the service runs from a fixed working directory, since `serve` keeps
//! `.env`, `jspf-sync.json` and its state files in the directory it runs from.

use anyhow::{bail, Context, Result};
use std::path::{Path, PathBuf};
use std::process::Command;

/// What goes into the unit file.
#[derive(Debug, Clone)]
pub struct UnitSpec {
    /// Absolute path to the jspf-sync binary.
    pub exe: PathBuf,
    /// Directory the service runs `serve` from.
    pub workdir: PathBuf,
    /// Extra arguments after `serve` (e.g. `--host 0.0.0.0`).
    pub serve_args: Vec<String>,
    /// `User=` for a system service; `None` for a user service.
    pub run_as: Option<String>,
    /// PATH for the service, so `beet` is found where the shell found it.
    pub path_env: Option<String>,
}

/// Where a unit lives and which systemctl instance manages it.
#[derive(Debug, Clone)]
pub struct Target {
    /// Service name without `.service`.
    pub name: String,
    /// True for a `systemctl --user` service.
    pub user: bool,
}

impl Target {
    /// Full path of the unit file.
    pub fn unit_path(&self) -> Result<PathBuf> {
        let file = format!("{}.service", self.name);
        if self.user {
            let base = match std::env::var_os("XDG_CONFIG_HOME").filter(|v| !v.is_empty()) {
                Some(dir) => PathBuf::from(dir),
                None => PathBuf::from(std::env::var_os("HOME").context("HOME isn't set")?)
                    .join(".config"),
            };
            Ok(base.join("systemd/user").join(file))
        } else {
            Ok(PathBuf::from("/etc/systemd/system").join(file))
        }
    }

    /// Run `systemctl [--user] <args>`, failing if it exits non-zero.
    fn systemctl(&self, args: &[&str]) -> Result<()> {
        let mut cmd = Command::new("systemctl");
        if self.user {
            cmd.arg("--user");
        }
        let status = cmd
            .args(args)
            .status()
            .context("running systemctl (is this a systemd system?)")?;
        if !status.success() {
            bail!("systemctl {} failed ({status})", args.join(" "));
        }
        Ok(())
    }

    /// The journalctl command that shows this service's logs.
    fn logs_hint(&self) -> String {
        let flag = if self.user { "--user " } else { "" };
        format!("journalctl {flag}-u {} -f", self.name)
    }
}

/// Render the systemd unit file.
pub fn render_unit(spec: &UnitSpec) -> String {
    let mut exec = vec![quote(&spec.exe.to_string_lossy()), "serve".to_string()];
    exec.extend(spec.serve_args.iter().map(|a| quote(a)));
    let mut out = String::from(
        "[Unit]\n\
         Description=jspf-sync playlist sync server\n\
         Wants=network-online.target\n\
         After=network-online.target\n\n\
         [Service]\n\
         Type=simple\n",
    );
    if let Some(user) = &spec.run_as {
        out.push_str(&format!("User={user}\n"));
    }
    out.push_str(&format!(
        "WorkingDirectory={}\n",
        quote(&spec.workdir.to_string_lossy())
    ));
    if let Some(path) = &spec.path_env {
        out.push_str(&format!("Environment={}\n", quote(&format!("PATH={path}"))));
    }
    out.push_str(&format!("ExecStart={}\n", exec.join(" ")));
    out.push_str("Restart=on-failure\nRestartSec=10\n\n[Install]\n");
    let wanted_by = if spec.run_as.is_some() {
        "multi-user.target"
    } else {
        "default.target"
    };
    out.push_str(&format!("WantedBy={wanted_by}\n"));
    out
}

/// Escape a value for a unit file: `%` and `$` are doubled so systemd doesn't
/// expand them, and values with spaces, quotes or backslashes are double-quoted.
fn quote(s: &str) -> String {
    let escaped = s.replace('%', "%%").replace('$', "$$");
    if escaped
        .chars()
        .any(|c| c.is_whitespace() || c == '"' || c == '\'' || c == '\\')
    {
        format!("\"{}\"", escaped.replace('\\', "\\\\").replace('"', "\\\""))
    } else {
        escaped
    }
}

/// Build the unit for this machine: this binary, `dir` (or the current
/// directory) as the working directory, and `run_as` (default: the user
/// `sudo` was run by) for a system service.
pub fn spec_for_here(
    dir: Option<&Path>,
    serve_args: Vec<String>,
    user_service: bool,
    run_as: Option<String>,
) -> Result<UnitSpec> {
    let exe = std::env::current_exe().context("finding the jspf-sync binary")?;
    let exe = exe.canonicalize().unwrap_or(exe);
    let dir = match dir {
        Some(d) => d.to_path_buf(),
        None => std::env::current_dir().context("reading the current directory")?,
    };
    let workdir = dir
        .canonicalize()
        .with_context(|| format!("{} doesn't exist", dir.display()))?;
    if !workdir.is_dir() {
        bail!("{} isn't a directory", workdir.display());
    }
    let run_as = if user_service {
        if run_as.is_some() {
            bail!("--run-as only works for a system service; a --user service always runs as you");
        }
        None
    } else if let Some(user) = run_as.filter(|u| !u.trim().is_empty()) {
        Some(user)
    } else {
        let user = std::env::var("SUDO_USER")
            .ok()
            .filter(|u| !u.is_empty() && u != "root")
            .or_else(|| std::env::var("USER").ok());
        Some(
            user.filter(|u| !u.is_empty())
                .context("can't tell which user to run as; set USER or run through sudo")?,
        )
    };
    Ok(UnitSpec {
        exe,
        workdir,
        serve_args,
        run_as,
        path_env: std::env::var("PATH").ok().filter(|p| !p.is_empty()),
    })
}

/// Fail early with a clear message anywhere but Linux.
fn require_linux() -> Result<()> {
    if !cfg!(target_os = "linux") {
        bail!("`jspf-sync daemon` installs a systemd service, so it only works on Linux. Use `daemon print` to see the unit.");
    }
    Ok(())
}

/// Write the unit, reload systemd, and enable and start the service.
pub fn install(target: &Target, spec: &UnitSpec, force: bool) -> Result<()> {
    require_linux()?;
    if let Some(user) = &spec.run_as {
        let known = Command::new("id")
            .arg("-u")
            .arg(user)
            .output()
            .map(|o| o.status.success())
            .unwrap_or(false);
        if !known {
            bail!("there's no user named {user} on this machine");
        }
    }
    let path = target.unit_path()?;
    if path.exists() && !force {
        bail!(
            "{} already exists; rerun with --force to replace it",
            path.display()
        );
    }
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)
            .with_context(|| format!("creating {}", parent.display()))?;
    }
    std::fs::write(&path, render_unit(spec)).map_err(|e| permission_hint(e, target, &path))?;
    println!("Wrote {}", path.display());
    target.systemctl(&["daemon-reload"])?;
    target.systemctl(&["enable", "--now", &format!("{}.service", target.name)])?;
    println!(
        "{} is running from {}.",
        target.name,
        spec.workdir.display()
    );
    if let Some(user) = &spec.run_as {
        println!("It runs as {user}, who needs to be able to read and write that folder, e.g.: sudo chown -R {user}: {}", spec.workdir.display());
    }
    println!("Logs: {}", target.logs_hint());
    if target.user {
        println!("A user service stops when you log out. To keep it running, run: sudo loginctl enable-linger {}", std::env::var("USER").unwrap_or_default());
    }
    Ok(())
}

/// Stop and disable the service, delete the unit, and reload systemd.
pub fn uninstall(target: &Target) -> Result<()> {
    require_linux()?;
    let path = target.unit_path()?;
    if !path.exists() {
        bail!("{} doesn't exist; nothing to uninstall", path.display());
    }
    // A unit that is already stopped or disabled is fine; keep going.
    if let Err(e) = target.systemctl(&["disable", "--now", &format!("{}.service", target.name)]) {
        eprintln!("Warning: {e}");
    }
    std::fs::remove_file(&path).map_err(|e| permission_hint(e, target, &path))?;
    target.systemctl(&["daemon-reload"])?;
    println!("Removed {}", path.display());
    Ok(())
}

/// Show `systemctl status` for the service.
pub fn status(target: &Target) -> Result<()> {
    require_linux()?;
    // status exits non-zero when the service is stopped; that's not an error here.
    let mut cmd = Command::new("systemctl");
    if target.user {
        cmd.arg("--user");
    }
    cmd.args(["status", "--no-pager", &format!("{}.service", target.name)])
        .status()
        .context("running systemctl")?;
    Ok(())
}

/// Turn a permission error on the unit file into a "use sudo" message.
fn permission_hint(e: std::io::Error, target: &Target, path: &Path) -> anyhow::Error {
    if e.kind() == std::io::ErrorKind::PermissionDenied && !target.user {
        anyhow::anyhow!(
            "no permission to change {}; run with sudo, or use --user for a user service",
            path.display()
        )
    } else {
        anyhow::Error::new(e).context(format!("changing {}", path.display()))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn spec() -> UnitSpec {
        UnitSpec {
            exe: PathBuf::from("/usr/local/bin/jspf-sync"),
            workdir: PathBuf::from("/srv/jspf sync"),
            serve_args: vec!["--host".into(), "0.0.0.0".into()],
            run_as: Some("music".into()),
            path_env: Some("/usr/bin:/home/music/.local/bin".into()),
        }
    }

    #[test]
    fn system_unit_has_user_workdir_and_args() {
        let unit = render_unit(&spec());
        assert!(unit.contains("User=music\n"));
        assert!(unit.contains("WorkingDirectory=\"/srv/jspf sync\"\n"));
        assert!(unit.contains("ExecStart=/usr/local/bin/jspf-sync serve --host 0.0.0.0\n"));
        assert!(unit.contains("Environment=PATH=/usr/bin:/home/music/.local/bin\n"));
        assert!(unit.contains("WantedBy=multi-user.target\n"));
        assert!(unit.contains("After=network-online.target\n"));
    }

    #[test]
    fn user_unit_has_no_user_line_and_targets_default() {
        let unit = render_unit(&UnitSpec {
            run_as: None,
            path_env: None,
            ..spec()
        });
        assert!(!unit.contains("User="));
        assert!(!unit.contains("Environment="));
        assert!(unit.contains("WantedBy=default.target\n"));
    }

    #[test]
    fn quote_escapes_specifiers_and_quotes() {
        assert_eq!(quote("plain"), "plain");
        assert_eq!(quote("100%"), "100%%");
        assert_eq!(quote("$HOME"), "$$HOME");
        assert_eq!(quote("a b"), "\"a b\"");
        assert_eq!(quote("say \"hi\""), "\"say \\\"hi\\\"\"");
        assert_eq!(quote("back\\slash"), "\"back\\\\slash\"");
    }

    #[test]
    fn unit_paths() {
        let sys = Target {
            name: "jspf-sync".into(),
            user: false,
        };
        assert_eq!(
            sys.unit_path().unwrap(),
            PathBuf::from("/etc/systemd/system/jspf-sync.service")
        );
        let user = Target {
            name: "music".into(),
            user: true,
        };
        assert!(user
            .unit_path()
            .unwrap()
            .ends_with("systemd/user/music.service"));
    }

    #[test]
    fn spec_for_here_rejects_missing_dir() {
        let err =
            spec_for_here(Some(Path::new("/definitely/not/here")), vec![], true, None).unwrap_err();
        assert!(err.to_string().contains("doesn't exist"));
    }

    #[test]
    fn spec_for_here_user_service_has_no_run_as() {
        let spec = spec_for_here(Some(Path::new(".")), vec![], true, None).unwrap();
        assert!(spec.run_as.is_none());
        assert!(spec.workdir.is_absolute());
    }

    #[test]
    fn run_as_overrides_the_sudo_user() {
        let spec =
            spec_for_here(Some(Path::new(".")), vec![], false, Some("music".into())).unwrap();
        assert_eq!(spec.run_as.as_deref(), Some("music"));
        assert!(render_unit(&spec).contains("User=music\n"));
    }

    #[test]
    fn run_as_is_rejected_for_user_services() {
        let err =
            spec_for_here(Some(Path::new(".")), vec![], true, Some("music".into())).unwrap_err();
        assert!(err.to_string().contains("--run-as"));
    }
}
