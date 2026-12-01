//! `cargo xtask package-linux [--allow-dirty] [--appimage]`, run on Linux: builds the release app and writes
//! `gravecord-dist/linux/gravecord-<version>-x86_64-linux.tar.gz`, a folder holding the `gravecord` binary, `app/assets`
//! beside it (where the app looks for them), the icon, a desktop entry and an install script for the user's own menu.
//! `--appimage` also lays out an AppDir next to it and, when `appimagetool` is on `PATH`, makes the AppImage from it.
//!
//! The source checks are the Windows package's: a clean tree on `integration` or `main`, or `--allow-dirty` for a
//! local test package, stamped dirty. The folder is an install the Linux updater can apply to: it carries an
//! `install.manifest` in the Windows record's format, and an update manifest signed with the release key (the
//! Windows package's key discipline, `package::signing_key`) as `update.manifest` with its detached signature
//! `update.manifest.sig`, naming the size and SHA-256 of the binary. The AppDir copies neither: an AppImage is
//! a single read-only file and is never offered an update.
//! `GRAVECORD_DIST_DIR` and `GRAVECORD_PACKAGE_SKIP_BUILD` work as they do there.

use crate::package;
use anyhow::{Context, Result, bail};
use std::path::{Path, PathBuf};
use std::process::Command;

const TARGET_DIR: &str = "target/dist-linux";
const NAME: &str = "gravecord";

/// The desktop entry the archive and the AppDir carry. `Exec` and `Icon` name the installed paths for the archive's
/// install script, which rewrites them; the AppImage reads them as names.
fn desktop_entry(exec: &str, icon: &str) -> String {
    format!(
        "[Desktop Entry]\nType=Application\nName=gravecord\nComment=Text and voice chat for gamers.\n\
         Exec={exec} --url -- %u\nIcon={icon}\nTerminal=false\nCategories=Network;InstantMessaging;\n\
         MimeType=x-scheme-handler/discord;\nStartupWMClass=gravecord\n"
    )
}

/// Installs the unpacked folder for the current user: a menu entry that also takes `discord://` links.
const INSTALL_SCRIPT: &str = r#"#!/bin/sh
# Adds gravecord to this user's application menu and makes it the handler of discord:// links.
set -e
here=$(cd "$(dirname "$0")" && pwd)
apps="${XDG_DATA_HOME:-$HOME/.local/share}/applications"
mkdir -p "$apps"
sed -e "s|^Exec=gravecord|Exec=\"$here/gravecord\"|" -e "s|^Icon=gravecord|Icon=$here/gravecord.png|" \
  "$here/gravecord.desktop" > "$apps/gravecord.desktop"
command -v xdg-mime >/dev/null && xdg-mime default gravecord.desktop x-scheme-handler/discord || true
command -v update-desktop-database >/dev/null && update-desktop-database "$apps" || true
echo "installed $apps/gravecord.desktop"
"#;

/// What an AppImage runs: the binary inside, with the AppDir as its folder.
const APP_RUN: &str = r#"#!/bin/sh
here=$(dirname "$(readlink -f "$0")")
exec "$here/usr/lib/gravecord/gravecord" "$@"
"#;

fn build(repo: &Path, commit: &str, dirty: bool) -> Result<()> {
    let status = Command::new("cargo")
        .current_dir(repo)
        .env("GRAVECORD_BUILD_COMMIT", commit)
        .env("GRAVECORD_BUILD_DIRTY", if dirty { "1" } else { "0" })
        .env_remove("GRAVECORD_CHANNEL")
        .env_remove("GRAVECORD_BUILD_VERSION")
        .env("CARGO_BUILD_JOBS", "4")
        .args(["build", "--release", "-j", "4", "--target-dir", TARGET_DIR])
        .args(["-p", "gravecord"])
        .status()
        .context("could not run cargo")?;
    if !status.success() {
        bail!("release build failed");
    }
    Ok(())
}

#[cfg(unix)]
fn make_executable(path: &Path) -> Result<()> {
    use std::os::unix::fs::PermissionsExt;
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o755))?;
    Ok(())
}

#[cfg(not(unix))]
fn make_executable(_: &Path) -> Result<()> {
    Ok(())
}

/// Lays out the archive's folder: `<dir>/gravecord`, `<dir>/app/assets`, the icon, the desktop entry, the script,
/// and the install record (`install.manifest`, the Windows record's format: a `version` line, then a `file` line
/// per file, the update manifest and its signature included — they are written right after staging).
fn stage(dir: &Path, binary: &Path, assets: &Path, icon: &Path, version: &str) -> Result<()> {
    if dir.exists() {
        std::fs::remove_dir_all(dir)?;
    }
    std::fs::create_dir_all(dir)?;
    std::fs::copy(binary, dir.join(NAME))?;
    make_executable(&dir.join(NAME))?;
    package::mirror(assets, &dir.join("app").join("assets"))?;
    std::fs::copy(icon, dir.join("gravecord.png"))?;
    std::fs::write(dir.join("gravecord.desktop"), desktop_entry(NAME, NAME))?;
    std::fs::write(dir.join("install.sh"), INSTALL_SCRIPT)?;
    make_executable(&dir.join("install.sh"))?;
    let mut files: Vec<String> = Vec::new();
    collect_files(dir, dir, &mut files)?;
    files.push("install.manifest".into());
    files.push("update.manifest".into());
    files.push("update.manifest.sig".into());
    files.sort();
    let mut record = format!("version {version}\n");
    for file in files {
        record.push_str(&format!("file {file}\n"));
    }
    std::fs::write(dir.join("install.manifest"), record)?;
    Ok(())
}

/// Every file under `dir`, as paths relative to `root` with `/` separators.
fn collect_files(root: &Path, dir: &Path, out: &mut Vec<String>) -> Result<()> {
    for item in std::fs::read_dir(dir)? {
        let item = item?;
        let path = item.path();
        if path.is_dir() {
            collect_files(root, &path, out)?;
        } else if let Ok(relative) = path.strip_prefix(root) {
            out.push(relative.to_string_lossy().replace('\\', "/"));
        }
    }
    Ok(())
}

/// Signs the staged folder's update manifest: the JSON the Linux updater reads (`app/src/updater.rs`,
/// `verify_linux_tree`) — format 1, the version, and the size and plain SHA-256 of the `gravecord` binary —
/// written as `update.manifest` with the Ed25519 signature over it in `update.manifest.sig`.
fn sign_update_manifest(
    staged: &Path,
    version: &str,
    key: &ed25519_dalek::SigningKey,
) -> Result<()> {
    use ed25519_dalek::Signer;
    use sha2::Digest;
    let binary = std::fs::read(staged.join(NAME))?;
    let manifest = serde_json::json!({
        "format": 1,
        "version": version,
        "channel": "stable",
        "package": {
            "name": NAME,
            "size": binary.len(),
            "sha256": package::hex(&sha2::Sha256::digest(&binary)),
        },
    });
    let manifest = serde_json::to_vec(&manifest)?;
    std::fs::write(staged.join("update.manifest"), &manifest)?;
    std::fs::write(staged.join("update.manifest.sig"), key.sign(&manifest).to_bytes())?;
    Ok(())
}

/// The AppDir layout `appimagetool` reads: `AppRun`, the desktop entry and the icon at the top, the program under
/// `usr/lib/gravecord` with its assets beside it.
fn stage_appdir(dir: &Path, staged: &Path) -> Result<()> {
    if dir.exists() {
        std::fs::remove_dir_all(dir)?;
    }
    let lib = dir.join("usr/lib/gravecord");
    std::fs::create_dir_all(&lib)?;
    std::fs::copy(staged.join(NAME), lib.join(NAME))?;
    make_executable(&lib.join(NAME))?;
    package::mirror(&staged.join("app"), &lib.join("app"))?;
    std::fs::copy(staged.join("gravecord.png"), dir.join("gravecord.png"))?;
    std::fs::write(dir.join("gravecord.desktop"), desktop_entry(NAME, NAME))?;
    std::fs::write(dir.join("AppRun"), APP_RUN)?;
    make_executable(&dir.join("AppRun"))?;
    Ok(())
}

pub fn run_args(repo: &Path, args: &[&str]) -> Result<()> {
    let mut allow_dirty = false;
    let mut appimage = false;
    for arg in args {
        match *arg {
            "--allow-dirty" => allow_dirty = true,
            "--appimage" => appimage = true,
            other => bail!(
                "unknown argument {other}: cargo xtask package-linux [--allow-dirty] [--appimage]"
            ),
        }
    }
    if !cfg!(target_os = "linux") {
        bail!("package-linux builds the Linux release and runs on Linux");
    }
    let source = package::read_source(repo)?;
    let skip_build = std::env::var_os("GRAVECORD_PACKAGE_SKIP_BUILD").is_some();
    if skip_build && !allow_dirty {
        bail!("GRAVECORD_PACKAGE_SKIP_BUILD needs --allow-dirty");
    }
    let dirty = package::verdict(&source, allow_dirty)? || skip_build;
    let version = package::app_version(repo)?;
    // The release key, before the build: the app is compiled with the public half (`ensure_key_source`
    // rewrites `app/src/release_key.rs` when the key is new — commit it with this build).
    let key = package::signing_key(&package::keys_dir()?)?;
    package::ensure_key_source(repo, &key)?;
    if !skip_build {
        build(repo, &source.commit, dirty)?;
    }
    let binary = repo.join(TARGET_DIR).join("release").join(NAME);
    let assets = repo.join("app/assets");
    let icon = repo.join("app/assets/branding/gravecord/app/gravecord_256.png");
    let dist = package::dist_dir(repo).join("linux");
    std::fs::create_dir_all(&dist)?;
    println!("version: {version}");
    println!("{}", package::commit_line(&source.commit, dirty));

    let folder = format!("gravecord-{version}-x86_64-linux");
    let staged = dist.join(&folder);
    stage(&staged, &binary, &assets, &icon, &version)?;
    sign_update_manifest(&staged, &version, &key)?;
    let archive: PathBuf = dist.join(format!("{folder}.tar.gz"));
    let status = Command::new("tar")
        .current_dir(&dist)
        .args(["-czf"])
        .arg(&archive)
        .arg(&folder)
        .status()
        .context("could not run tar")?;
    if !status.success() {
        bail!("tar failed");
    }
    println!(
        "archive: {} ({:.1} MiB; app {:.1} MiB)",
        archive.display(),
        std::fs::metadata(&archive)?.len() as f64 / 1048576.0,
        std::fs::metadata(&binary)?.len() as f64 / 1048576.0,
    );
    if appimage {
        let appdir = dist.join("gravecord.AppDir");
        stage_appdir(&appdir, &staged)?;
        println!("appdir: {}", appdir.display());
        let image = dist.join(format!("gravecord-{version}-x86_64.AppImage"));
        match Command::new("appimagetool")
            .env("ARCH", "x86_64")
            .arg(&appdir)
            .arg(&image)
            .status()
        {
            Ok(status) if status.success() => println!("appimage: {}", image.display()),
            Ok(_) => bail!("appimagetool failed"),
            Err(_) => println!(
                "appimagetool is not on PATH: run `appimagetool {}`",
                appdir.display()
            ),
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_desktop_entry_opens_discord_links() {
        let entry = desktop_entry("gravecord", "gravecord");
        assert!(entry.starts_with("[Desktop Entry]\n"));
        assert!(entry.contains("\nExec=gravecord --url -- %u\n"));
        assert!(entry.contains("\nMimeType=x-scheme-handler/discord;\n"));
        // The install script rewrites exactly these two lines.
        assert!(INSTALL_SCRIPT.contains("s|^Exec=gravecord|"));
        assert!(INSTALL_SCRIPT.contains("s|^Icon=gravecord|"));
    }

    #[test]
    fn the_staged_folder_has_the_binary_its_assets_and_the_menu_files() {
        let root =
            std::env::temp_dir().join(format!("gravecord-stage-test-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let input = root.join("in");
        std::fs::create_dir_all(input.join("assets/icons")).unwrap();
        std::fs::write(input.join("bin"), b"elf").unwrap();
        std::fs::write(input.join("assets/icons/a.svg"), b"<svg/>").unwrap();
        std::fs::write(input.join("icon.png"), b"png").unwrap();
        let out = root.join("out");
        stage(
            &out,
            &input.join("bin"),
            &input.join("assets"),
            &input.join("icon.png"),
            "9.9.9",
        )
        .unwrap();
        assert!(out.join("gravecord").is_file());
        assert!(out.join("app/assets/icons/a.svg").is_file());
        assert!(out.join("gravecord.png").is_file());
        assert!(out.join("gravecord.desktop").is_file());
        assert!(out.join("install.sh").is_file());
        let record = std::fs::read_to_string(out.join("install.manifest")).unwrap();
        assert!(record.starts_with("version 9.9.9\n"));
        assert!(record.contains("file gravecord\n"));
        assert!(record.contains("file app/assets/icons/a.svg\n"));
        assert!(record.contains("file update.manifest.sig\n"));
        let appdir = root.join("AppDir");
        stage_appdir(&appdir, &out).unwrap();
        assert!(appdir.join("AppRun").is_file());
        assert!(appdir.join("usr/lib/gravecord/gravecord").is_file());
        assert!(
            appdir
                .join("usr/lib/gravecord/app/assets/icons/a.svg")
                .is_file()
        );
        let _ = std::fs::remove_dir_all(&root);
    }
}
