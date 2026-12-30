//! GDM boot/login screen theme setup and automatic re-apply after GNOME Shell updates.
//!
//! GNOME Shell's GDM greeter paints `#lockDialogGroup` with a solid color from
//! `/usr/share/gnome-shell/gnome-shell-theme.gresource` and ignores user gsettings.
//! We patch that CSS once to load a fixed, world-readable image path (default
//! `/var/lib/wallspin/login.jpg`) and install a tiny oneshot systemd unit
//! (`wallspin-gdm.service`, running before `display-manager.service`) that verifies
//! the marker in <1 ms on normal boots and automatically re-patches if a package
//! update replaced `gnome-shell-theme.gresource`.
use anyhow::{Context, Result, bail};
use std::os::unix::fs::PermissionsExt;
use std::path::Path;
use std::process::Command;

pub const GRESOURCE_PATH: &str = "/usr/share/gnome-shell/gnome-shell-theme.gresource";
const BACKUP_PATH: &str = "/usr/share/gnome-shell/gnome-shell-theme.gresource.wallspin-orig";
pub const SERVICE_PATH: &str = "/etc/systemd/system/wallspin-gdm.service";

const MARKER_PREFIX: &str = "/* wallspin-login: ";
const MARKER_END: &str = "/* /wallspin-login */";

fn marker_for(uri: &str) -> String {
    format!("{MARKER_PREFIX}{uri} */")
}

/// True when the GDM theme currently points at `login_path` and the boot service is installed.
pub fn is_installed(login_path: &Path) -> bool {
    let uri = crate::gnome::file_uri(login_path);
    Path::new(SERVICE_PATH).exists() && gresource_has_bytes(Path::new(GRESOURCE_PATH), marker_for(&uri).as_bytes())
}

fn gresource_has_bytes(path: &Path, needle: &[u8]) -> bool {
    let Ok(bytes) = std::fs::read(path) else { return false };
    !needle.is_empty() && bytes.windows(needle.len()).any(|w| w == needle)
}

fn is_root() -> bool {
    unsafe { libc::geteuid() == 0 }
}

/// Strip any previous wallspin block and append a `#lockDialogGroup` rule for `uri`.
pub fn patch_css(css: &str, uri: &str) -> String {
    let mut cleaned = css.to_string();
    while let Some(start) = cleaned.find(MARKER_PREFIX) {
        if let Some(rel_end) = cleaned[start..].find(MARKER_END) {
            let end = start + rel_end + MARKER_END.len();
            cleaned.replace_range(start..end, "");
        } else {
            break;
        }
    }
    let trimmed = cleaned.trim_end();
    let marker = marker_for(uri);
    format!(
        "{trimmed}\n\n{marker}\n#lockDialogGroup {{\n  background-color: #222226;\n  background-image: url(\"{uri}\");\n  background-repeat: no-repeat;\n  background-size: cover;\n  background-position: center;\n}}\n{MARKER_END}\n"
    )
}

fn xml_escape(s: &str) -> String {
    s.replace('&', "&amp;").replace('<', "&lt;").replace('>', "&gt;").replace('"', "&quot;")
}

fn restorecon(path: &Path) {
    let _ = Command::new("restorecon").arg("-F").arg(path).status();
}

/// Patch `gnome-shell-theme.gresource` if not already pointing at `login_path`.
/// Returns `Ok(true)` if modified, `Ok(false)` if already up-to-date.
pub fn patch_gresource(login_path: &Path) -> Result<bool> {
    let gres = Path::new(GRESOURCE_PATH);
    anyhow::ensure!(gres.exists(), "{GRESOURCE_PATH} not found (is GNOME Shell installed?)");

    let uri = crate::gnome::file_uri(login_path);
    let marker = marker_for(&uri);
    if gresource_has_bytes(gres, marker.as_bytes()) {
        return Ok(false);
    }

    let backup = Path::new(BACKUP_PATH);
    let source = if !gresource_has_bytes(gres, MARKER_PREFIX.as_bytes()) {
        // Stock gresource (first install or freshly updated by package manager): save as backup.
        std::fs::copy(gres, backup).with_context(|| format!("backing up {GRESOURCE_PATH}"))?;
        gres
    } else if backup.exists() {
        backup
    } else {
        gres
    };

    let list_out = Command::new("gresource")
        .arg("list")
        .arg(source)
        .output()
        .context("running `gresource list` (install glib2-tools / libglib2.0-bin)")?;
    if !list_out.status.success() {
        bail!("gresource list failed: {}", String::from_utf8_lossy(&list_out.stderr).trim());
    }
    let entries: Vec<String> = String::from_utf8_lossy(&list_out.stdout)
        .lines()
        .map(str::trim)
        .filter(|l| !l.is_empty())
        .map(ToOwned::to_owned)
        .collect();
    anyhow::ensure!(!entries.is_empty(), "no resources found in {}", source.display());

    let prefix = "/org/gnome/shell/theme";
    let tmpdir = std::env::temp_dir().join(format!("wallspin-gdm-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&tmpdir);
    std::fs::create_dir_all(&tmpdir)?;

    let res = (|| -> Result<()> {
        let mut rel_files = Vec::with_capacity(entries.len());
        let mut patched_any = false;
        for entry in &entries {
            let rel = entry
                .strip_prefix(prefix)
                .map(|s| s.trim_start_matches('/'))
                .unwrap_or_else(|| entry.trim_start_matches('/'));
            let out_file = tmpdir.join(rel);
            if let Some(parent) = out_file.parent() {
                std::fs::create_dir_all(parent)?;
            }
            let extracted = Command::new("gresource")
                .args(["extract", &source.to_string_lossy(), entry])
                .output()
                .with_context(|| format!("extracting {entry}"))?;
            if !extracted.status.success() {
                bail!("gresource extract {entry} failed");
            }
            if rel.ends_with(".css")
                && let Ok(txt) = std::str::from_utf8(&extracted.stdout)
                && txt.contains("#lockDialogGroup")
            {
                let patched = patch_css(txt, &uri);
                std::fs::write(&out_file, patched.as_bytes())?;
                patched_any = true;
            } else {
                std::fs::write(&out_file, &extracted.stdout)?;
            }
            rel_files.push(rel.to_string());
        }
        anyhow::ensure!(patched_any, "no #lockDialogGroup rule found in {}", source.display());

        let mut xml = format!("<?xml version=\"1.0\" encoding=\"UTF-8\"?>\n<gresources>\n  <gresource prefix=\"{prefix}\">\n");
        for f in &rel_files {
            xml.push_str(&format!("    <file>{}</file>\n", xml_escape(f)));
        }
        xml.push_str("  </gresource>\n</gresources>\n");
        let xml_path = tmpdir.join("gnome-shell-theme.gresource.xml");
        std::fs::write(&xml_path, xml)?;

        let compiled = tmpdir.join("gnome-shell-theme.gresource");
        let out = Command::new("glib-compile-resources")
            .arg("--sourcedir")
            .arg(&tmpdir)
            .arg("--target")
            .arg(&compiled)
            .arg(&xml_path)
            .output()
            .context("running `glib-compile-resources` (install glib2-devel / libglib2.0-dev-bin)")?;
        if !out.status.success() {
            bail!("glib-compile-resources failed: {}", String::from_utf8_lossy(&out.stderr).trim());
        }

        // Copy into the target directory first so rename is atomic and inherits SELinux context.
        let stage = Path::new("/usr/share/gnome-shell/gnome-shell-theme.gresource.wallspin-tmp");
        std::fs::copy(&compiled, stage)?;
        std::fs::set_permissions(stage, std::fs::Permissions::from_mode(0o644))?;
        std::fs::rename(stage, gres)?;
        restorecon(gres);
        Ok(())
    })();

    let _ = std::fs::remove_dir_all(&tmpdir);
    res?;
    Ok(true)
}

fn prepare_dir(login_path: &Path, owner: Option<(u32, u32)>) -> Result<()> {
    let dir = login_path.parent().context("login_path has no parent directory")?;
    std::fs::create_dir_all(dir).with_context(|| format!("creating {}", dir.display()))?;
    std::fs::set_permissions(dir, std::fs::Permissions::from_mode(0o755))?;
    if let Some((uid, gid)) = owner {
        use std::ffi::CString;
        use std::os::unix::ffi::OsStrExt;
        let c = CString::new(dir.as_os_str().as_bytes())?;
        let rc = unsafe { libc::chown(c.as_ptr(), uid, gid) };
        if rc != 0 {
            return Err(std::io::Error::last_os_error()).with_context(|| format!("chown {}", dir.display()));
        }
    }
    restorecon(dir);
    Ok(())
}

/// Root-owned copy of the binary for the boot unit when wallspin runs from a home dir
/// (e.g. `~/.cargo/bin`): SELinux denies init executing `user_home_t`, and a
/// user-writable binary must not run as root anyway.
const SERVICE_EXE: &str = "/usr/local/libexec/wallspin";

fn service_exe(exe: &Path) -> Result<std::path::PathBuf> {
    if exe.starts_with("/usr/") && !exe.starts_with("/usr/local/") {
        return Ok(exe.to_path_buf());
    }
    let dest = Path::new(SERVICE_EXE);
    if exe == dest {
        return Ok(dest.to_path_buf());
    }
    let dir = dest.parent().context("SERVICE_EXE has no parent")?;
    std::fs::create_dir_all(dir).with_context(|| format!("creating {}", dir.display()))?;
    let stage = dir.join(".wallspin.tmp");
    std::fs::copy(exe, &stage).with_context(|| format!("copying {} -> {}", exe.display(), stage.display()))?;
    std::fs::set_permissions(&stage, std::fs::Permissions::from_mode(0o755))?;
    std::fs::rename(&stage, dest)?;
    restorecon(dest);
    Ok(dest.to_path_buf())
}

fn install_service(exe: &Path, login_path: &Path) -> Result<()> {
    let exe = service_exe(exe)?;
    let unit = format!(
        "[Unit]\n\
         Description=Ensure wallspin GDM login screen wallpaper theme\n\
         Before=display-manager.service gdm.service\n\
         ConditionPathExists={GRESOURCE_PATH}\n\n\
         [Service]\n\
         Type=oneshot\n\
         ExecStart=\"{}\" login-setup --ensure --path \"{}\"\n\n\
         [Install]\n\
         WantedBy=multi-user.target\n",
        exe.display(),
        login_path.display(),
    );
    std::fs::write(SERVICE_PATH, unit).with_context(|| format!("writing {SERVICE_PATH}"))?;
    let _ = Command::new("systemctl").args(["daemon-reload"]).status();
    let st = Command::new("systemctl").args(["enable", "wallspin-gdm.service"]).status().context("enabling wallspin-gdm.service")?;
    anyhow::ensure!(st.success(), "systemctl enable wallspin-gdm.service failed");
    Ok(())
}

pub fn parse_owner(s: &str) -> Result<(u32, u32)> {
    let (u, g) = s.split_once(':').context("expected uid:gid")?;
    Ok((u.parse()?, g.parse()?))
}

fn current_owner() -> (u32, u32) {
    unsafe { (libc::getuid(), libc::getgid()) }
}

/// Elevate via `pkexec` when invoked as a non-root user.
fn elevate(exe: &Path, args: &[String]) -> Result<()> {
    let st = Command::new("pkexec")
        .arg(exe)
        .args(args)
        .status()
        .context("running pkexec (try running with sudo instead)")?;
    anyhow::ensure!(st.success(), "privileged setup cancelled or failed");
    Ok(())
}

/// Set up public folder, patch GDM theme, and enable the boot persistence service.
pub fn setup(login_path: &Path, owner: Option<(u32, u32)>, exe: &Path) -> Result<String> {
    if !is_root() {
        let (uid, gid) = owner.unwrap_or_else(current_owner);
        let args = vec![
            "login-setup".into(),
            "--apply".into(),
            "--user".into(),
            format!("{uid}:{gid}"),
            "--path".into(),
            login_path.to_string_lossy().into_owned(),
        ];
        elevate(exe, &args)?;
        return Ok(format!(
            "boot login screen configured ({}); auto-reapply service enabled",
            login_path.display()
        ));
    }
    prepare_dir(login_path, owner)?;
    let patched = patch_gresource(login_path)?;
    install_service(exe, login_path)?;
    Ok(if patched {
        format!("patched GDM theme for {} and enabled wallspin-gdm.service", login_path.display())
    } else {
        format!("GDM theme already configured for {}; wallspin-gdm.service enabled", login_path.display())
    })
}

/// Fast-path check called by `wallspin-gdm.service` before GDM starts.
pub fn ensure(login_path: &Path) -> Result<String> {
    anyhow::ensure!(is_root(), "--ensure must run as root");
    let patched = patch_gresource(login_path)?;
    Ok(if patched {
        format!("re-applied GDM theme for {}", login_path.display())
    } else {
        "GDM theme already up to date".into()
    })
}

/// Remove the boot service and restore the original GDM theme from backup.
pub fn remove(exe: &Path) -> Result<String> {
    if !is_root() {
        elevate(exe, &["login-setup".into(), "--remove".into()])?;
        return Ok("restored stock GDM theme and removed wallspin-gdm.service".into());
    }
    let _ = Command::new("systemctl").args(["disable", "wallspin-gdm.service"]).status();
    if Path::new(SERVICE_PATH).exists() {
        let _ = std::fs::remove_file(SERVICE_PATH);
    }
    let _ = std::fs::remove_file(SERVICE_EXE);
    let _ = Command::new("systemctl").args(["daemon-reload"]).status();
    let backup = Path::new(BACKUP_PATH);
    let gres = Path::new(GRESOURCE_PATH);
    if backup.exists() {
        let stage = Path::new("/usr/share/gnome-shell/gnome-shell-theme.gresource.wallspin-tmp");
        std::fs::copy(backup, stage)?;
        std::fs::set_permissions(stage, std::fs::Permissions::from_mode(0o644))?;
        std::fs::rename(stage, gres)?;
        let _ = std::fs::remove_file(backup);
        restorecon(gres);
    }
    Ok("restored stock GDM theme and removed wallspin-gdm.service".into())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn patch_css_appends_and_replaces_cleanly() {
        let base = "#lockDialogGroup {\n  background-color: #222226; }\n";
        let once = patch_css(base, "file:///var/lib/wallspin/login.jpg");
        assert!(once.contains("/* wallspin-login: file:///var/lib/wallspin/login.jpg */"));
        assert!(once.contains("background-image: url(\"file:///var/lib/wallspin/login.jpg\");"));

        let twice = patch_css(&once, "file:///var/lib/wallspin/other.jpg");
        assert!(!twice.contains("login.jpg"));
        assert_eq!(twice.matches(MARKER_PREFIX).count(), 1);
        assert!(twice.contains("background-image: url(\"file:///var/lib/wallspin/other.jpg\");"));
    }
}
