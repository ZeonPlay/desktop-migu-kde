//! Download beside the installation, so a verified replacement can be swapped
//! in on the same volume. Never write inside the running signed bundle.
use super::{ASSET, COUNT, release::Release, system};
use anyhow::{Context, Result, ensure};
use std::{
    env, fs,
    path::{Path, PathBuf},
    time::{SystemTime, UNIX_EPOCH},
};

#[cfg(target_os = "macos")]
const BINARY: &str = "Contents/MacOS/migu";

#[cfg(target_os = "linux")]
const APPIMAGE: &str = "Desktop-Migu-x86_64.AppImage";

/// The path to replace and the specific signed asset for that installation.
pub(super) fn installation() -> Result<(PathBuf, &'static str)> {
    let exe = env::current_exe()?;
    #[cfg(unix)]
    let exe = exe.canonicalize()?;
    #[cfg(target_os = "macos")]
    {
        let bundle = exe.ancestors().nth(3).context("Missing app bundle")?;
        ensure!(
            bundle.extension().is_some_and(|ext| ext == "app") && bundle.join(BINARY) == exe,
            "Not running from an app bundle"
        );
        ensure!(
            !bundle
                .components()
                .any(|c| c.as_os_str() == "AppTranslocation"),
            "Move the app to a writable directory first"
        );
        Ok((bundle.to_owned(), ASSET))
    }
    #[cfg(not(target_os = "macos"))]
    {
        ensure!(!cfg!(debug_assertions), "Development build");
        #[cfg(target_os = "linux")]
        if let Some(image) = crate::appimage::path(&exe)? {
            ensure!(
                cfg!(target_arch = "x86_64"),
                "No AppImage for this architecture"
            );
            check_binary(&image)?;
            return Ok((image, APPIMAGE));
        }
        let parent = exe.parent().context("Missing installation directory")?;
        ensure!(
            !parent.ends_with("target/release") && !parent.ends_with("target/debug"),
            "Development build"
        );
        Ok((exe, ASSET))
    }
}

/// Owned temporary directory. A failed download or verification never changes
/// the current install, and a cancelled request drops its staged files.
pub(super) struct Staging(pub(super) PathBuf);
impl Staging {
    pub(super) fn new(parent: &Path) -> Result<Self> {
        let nonce = SystemTime::now().duration_since(UNIX_EPOCH)?.as_nanos();
        let path = parent.join(format!(".migu-update-{}-{nonce}", std::process::id()));
        #[cfg(unix)]
        {
            use std::os::unix::fs::DirBuilderExt;
            fs::DirBuilder::new().mode(0o700).create(&path)?;
        }
        #[cfg(not(unix))]
        fs::create_dir(&path)?;
        Ok(Self(path))
    }
}
impl Drop for Staging {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

pub(super) fn writable(path: &Path) -> bool {
    // A removable or system-managed install may be read-only.
    path.parent()
        .is_some_and(|parent| Staging::new(parent).is_ok())
}

pub(super) struct Prepared {
    staging: Staging,
    target: PathBuf,
    candidate: PathBuf,
}

impl Prepared {
    pub(super) fn download(release: &Release) -> Result<Self> {
        let (target, asset) = installation()?;
        let staging = Staging::new(target.parent().context("Missing parent")?)?;
        let archive = staging.0.join(asset);
        release.download(&archive)?;
        #[cfg(target_os = "linux")]
        if asset == APPIMAGE {
            return Self::image(staging, target, archive);
        }
        let candidate = extract(&archive, &staging.0, release.version)?;
        fs::remove_file(archive)?;
        Ok(Self {
            staging,
            target,
            candidate,
        })
    }

    #[cfg(target_os = "linux")]
    fn image(staging: Staging, target: PathBuf, candidate: PathBuf) -> Result<Self> {
        use std::os::unix::fs::PermissionsExt;
        // The signed image is itself the executable. Retain regular mode bits
        // from the installed file before handing it to the usual atomic swap.
        crate::appimage::check(&candidate)?;
        let mode = target.symlink_metadata()?.permissions().mode() & 0o777;
        fs::set_permissions(&candidate, fs::Permissions::from_mode(mode))?;
        check_binary(&candidate)?;
        Ok(Self {
            staging,
            target,
            candidate,
        })
    }
}

fn extract(archive: &Path, output: &Path, _version: super::Version) -> Result<PathBuf> {
    #[cfg(target_os = "macos")]
    let member = "Desktop Migu.app";
    #[cfg(windows)]
    let member = "Desktop Migu.exe";
    #[cfg(not(any(windows, target_os = "macos")))]
    let member = &format!("{}/migu", ASSET.trim_end_matches(".tar.gz"));
    // Extract only the shipped app, never the installer or desktop scripts.
    let status = system("tar")
        .env_remove("TAR_OPTIONS")
        .arg("-xf")
        .arg(archive)
        .arg("-C")
        .arg(output)
        .arg(member)
        .status()?;
    ensure!(status.success(), "Could not unpack the release");
    let candidate = output.join(member);
    #[cfg(target_os = "macos")]
    {
        let [major, minor, patch, ..] = _version;
        let version = format!("{major}.{minor}.{patch}");
        ensure!(candidate.symlink_metadata()?.is_dir(), "Missing app bundle");
        for (key, expected) in [
            ("CFBundleIdentifier", crate::strings::APP_ID),
            ("CFBundleExecutable", "migu"),
            ("CFBundleShortVersionString", &version),
        ] {
            let plist = system("plutil")
                .args(["-extract", key, "raw"])
                .arg(candidate.join("Contents/Info.plist"))
                .output()?;
            ensure!(
                plist.status.success() && String::from_utf8_lossy(&plist.stdout).trim() == expected,
                "Unexpected bundle {key}"
            );
        }
        let signature = system("codesign")
            .args(["--verify", "--deep", "--strict"])
            .arg(&candidate)
            .status()?;
        ensure!(signature.success(), "Invalid app signature");
        check_binary(&candidate.join(BINARY))?;
    }
    #[cfg(not(target_os = "macos"))]
    check_binary(&candidate)?;
    Ok(candidate)
}

fn check_binary(path: &Path) -> Result<()> {
    let metadata = path.symlink_metadata()?;
    ensure!(
        metadata.is_file() && metadata.len() > 0,
        "Missing release executable"
    );
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        ensure!(
            metadata.permissions().mode() & 0o111 != 0,
            "Release is not executable"
        );
    }
    Ok(())
}

#[cfg(unix)]
fn exchange(a: &Path, b: &Path) -> Result<()> {
    use std::{ffi::CString, os::unix::ffi::OsStrExt};
    let a = CString::new(a.as_os_str().as_bytes())?;
    let b = CString::new(b.as_os_str().as_bytes())?;
    #[cfg(target_os = "macos")]
    let result = {
        unsafe extern "C" {
            fn renamex_np(
                a: *const std::ffi::c_char,
                b: *const std::ffi::c_char,
                flags: u32,
            ) -> i32;
        }
        const RENAME_SWAP: u32 = 2;
        // SAFETY: Both paths are NUL-terminated and live through the call.
        unsafe { renamex_np(a.as_ptr(), b.as_ptr(), RENAME_SWAP) }
    };
    #[cfg(target_os = "linux")]
    // SAFETY: Absolute, NUL-terminated paths with no borrowed pointers escaping.
    let result = unsafe {
        libc::renameat2(
            libc::AT_FDCWD,
            a.as_ptr(),
            libc::AT_FDCWD,
            b.as_ptr(),
            libc::RENAME_EXCHANGE,
        )
    };
    #[cfg(not(any(target_os = "macos", target_os = "linux")))]
    let result = -1;
    if result != 0 {
        return Err(std::io::Error::last_os_error().into());
    }
    Ok(())
}

#[cfg(unix)]
pub struct Restart {
    replacement: Prepared,
    command: std::process::Command,
}

#[cfg(unix)]
impl Prepared {
    pub(super) fn activate(self, count: usize) -> Result<Restart> {
        // Capture the group before shutdown can remove any of its windows.
        #[cfg(target_os = "macos")]
        let exe = self.target.join(BINARY);
        #[cfg(not(target_os = "macos"))]
        let exe = &self.target;
        let mut command = std::process::Command::new(exe);
        command
            .env(COUNT, count.to_string())
            .env_remove("MIGU_RETURNING");
        #[cfg(target_os = "linux")]
        if self.candidate.file_name() == Some(APPIMAGE.as_ref()) && crate::appimage::extracted() {
            command.arg("--appimage-extract-and-run");
        }
        if env::args_os().any(|arg| arg == "--windowed") {
            command.arg("--windowed");
        }
        exchange(&self.candidate, &self.target)?;
        Ok(Restart {
            replacement: self,
            command,
        })
    }
}

#[cfg(unix)]
impl Restart {
    pub fn launch(self) -> Result<()> {
        let Self {
            replacement,
            mut command,
        } = self;
        if let Err(error) = command.spawn() {
            if let Err(rollback) = exchange(&replacement.candidate, &replacement.target) {
                // Preserve the backup for recovery even if its parent was moved.
                eprintln!(
                    "Previous installation at {}",
                    replacement.candidate.display()
                );
                std::mem::forget(replacement.staging);
                return Err(rollback.context("Could not restore previous installation"));
            }
            command
                .spawn()
                .context("Could not restart previous installation")?;
            return Err(error.into());
        }
        Ok(())
    }
}

#[cfg(windows)]
pub struct Restart;

#[cfg(windows)]
impl Prepared {
    pub(super) fn activate(self, count: usize) -> Result<Restart> {
        // A running Windows image may be locked. The system helper waits for
        // this process, keeps a backup, and starts the new executable in place.
        // Paths are passed as data, never interpolated into PowerShell source.
        system(r"WindowsPowerShell\v1.0\powershell")
            .args([
                "-NoLogo",
                "-NoProfile",
                "-NonInteractive",
                "-Command",
                include_str!("replace.ps1"),
            ])
            .env("MIGU_PARENT", std::process::id().to_string())
            .env("MIGU_TARGET", &self.target)
            .env("MIGU_SOURCE", &self.candidate)
            .env(
                "MIGU_WINDOWED",
                if env::args_os().any(|s| s == "--windowed") {
                    "1"
                } else {
                    "0"
                },
            )
            .env(COUNT, count.to_string())
            .spawn()
            .context("Start update helper")?;
        // The helper now owns the staged files.
        std::mem::forget(self.staging);
        Ok(Restart)
    }
}

#[cfg(windows)]
impl Restart {
    pub fn launch(self) -> Result<()> {
        Ok(())
    }
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;

    fn fixture() -> (Staging, Prepared) {
        let root = Staging::new(&env::temp_dir()).unwrap();
        let staging = Staging::new(&root.0).unwrap();
        let target = root.0.join("Running Migu");
        let candidate = staging.0.join("Next Migu");
        fs::write(&target, "original").unwrap();
        let prepared = Prepared {
            staging,
            target,
            candidate,
        };
        (root, prepared)
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn an_appimage_preserves_its_name_mode_and_group_and_can_roll_back() {
        use std::os::unix::fs::PermissionsExt;
        let (
            _root,
            Prepared {
                staging,
                target,
                candidate,
            },
        ) = fixture();
        fs::set_permissions(&target, fs::Permissions::from_mode(0o750)).unwrap();
        // A type 2 header without the rest of the executable fails at launch.
        let bad_image = b"\x7fELF\x02\x01\x01\x00AI\x02";
        fs::write(&candidate, bad_image).unwrap();
        let prepared = Prepared::image(staging, target.clone(), candidate).unwrap();
        let restart = prepared.activate(3).unwrap();
        assert_eq!(restart.command.get_program(), target);
        assert!(
            restart
                .command
                .get_envs()
                .any(|(k, v)| k == COUNT && v == Some("3".as_ref()))
        );
        assert_eq!(
            fs::metadata(&target).unwrap().permissions().mode() & 0o777,
            0o750
        );
        assert_eq!(fs::read(&target).unwrap(), bad_image);
        assert!(restart.launch().is_err());
        assert_eq!(fs::read_to_string(&target).unwrap(), "original");
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn a_tarball_cannot_replace_an_appimage() {
        let (
            _root,
            Prepared {
                staging,
                target,
                candidate,
            },
        ) = fixture();
        fs::write(&candidate, "not an AppImage").unwrap();
        assert!(Prepared::image(staging, target.clone(), candidate).is_err());
        assert_eq!(fs::read_to_string(target).unwrap(), "original");
    }

    #[test]
    fn failed_exchange_leaves_the_current_installation_intact() {
        let (_root, prepared) = fixture();
        let target = prepared.target.clone();
        let staging = prepared.staging.0.clone();
        assert!(prepared.activate(1).is_err());
        assert_eq!(fs::read_to_string(target).unwrap(), "original");
        assert!(!staging.exists());
    }

    #[test]
    fn restart_remembers_the_group_at_update_time() {
        use crate::update::{Completed, Updates};
        for count in [1, 2, 3] {
            let (_root, prepared) = fixture();
            fs::write(&prepared.candidate, "replacement").unwrap();
            let mut updates = Updates::default();
            assert!(updates.complete(Ok(Completed::Downloaded(prepared)), count));
            let restart = updates.restart.unwrap();
            let actual = restart.command.get_envs().find(|(key, _)| *key == COUNT);
            assert_eq!(actual.unwrap().1.unwrap(), count.to_string().as_str());
        }
    }

    #[test]
    fn an_unlaunchable_replacement_restores_the_original_path() {
        let (_root, prepared) = fixture();
        let target = prepared.target.clone();
        let staging = prepared.staging.0.clone();
        fs::write(&prepared.candidate, "not an executable").unwrap();
        let restart = prepared.activate(2).unwrap();
        assert_eq!(fs::read_to_string(&target).unwrap(), "not an executable");
        assert!(restart.launch().is_err());
        assert_eq!(fs::read_to_string(target).unwrap(), "original");
        assert!(!staging.exists());
    }
}
