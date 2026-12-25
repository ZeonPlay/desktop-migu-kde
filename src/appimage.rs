//! AppRun points into a temporary mount. Login and updates need the outer file.
use anyhow::{Context, Result, ensure};
use std::{
    env, fs,
    io::Read,
    path::{Path, PathBuf},
};

pub fn path(exe: &Path) -> Result<Option<PathBuf>> {
    let mount = env::var_os("APPDIR").map(PathBuf::from);
    let image = env::var_os("APPIMAGE").map(PathBuf::from);
    resolve(exe, mount.as_deref(), image.as_deref())
}

// The pinned type 2 runtime consumes --appimage-extract-and-run before it
// launches AppRun. Preserve that mode across logins and update restarts on
// machines without FUSE.
pub fn extracted() -> bool {
    env::var_os("APPDIR").is_some_and(|mount| {
        Path::new(&mount)
            .file_name()
            .is_some_and(|name| name.as_encoded_bytes().starts_with(b"appimage_extracted_"))
    })
}

fn resolve(exe: &Path, mount: Option<&Path>, image: Option<&Path>) -> Result<Option<PathBuf>> {
    let Some(mount) = mount else {
        ensure!(image.is_none(), "Missing AppImage mount");
        return Ok(None);
    };
    // Other AppImages can pass both variables to an ordinary installation.
    let mount = mount.canonicalize()?;
    if exe.canonicalize()? != mount.join("usr/bin/migu") {
        return Ok(None);
    }
    let image = image
        .filter(|p| p.is_absolute())
        .context("Missing absolute AppImage path")?;
    let image = image.canonicalize()?;
    ensure!(
        !image.starts_with(&mount),
        "AppImage path points inside its mount"
    );
    check(&image)?;
    Ok(Some(image))
}

// Type 2 images have an ELF header with an AppImage marker at offset eight.
// A user can rename the file, so its suffix is not a reliable identifier.
pub fn check(path: &Path) -> Result<()> {
    ensure!(path.symlink_metadata()?.is_file(), "Missing AppImage file");
    let mut header = [0; 11];
    fs::File::open(path)?.read_exact(&mut header)?;
    ensure!(
        header.starts_with(b"\x7fELF") && &header[8..] == b"AI\x02",
        "Invalid type 2 AppImage"
    );
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_the_mounted_app_uses_its_permanent_image() {
        let tmp = env::temp_dir().join(format!("migu-image-{}", std::process::id()));
        let mount = tmp.join("mount");
        let exe = mount.join("usr/bin/migu");
        fs::create_dir_all(exe.parent().unwrap()).unwrap();
        fs::write(&exe, "program").unwrap();
        let image = tmp.join("Desktop Migu");
        let link = tmp.join("latest");
        fs::write(&image, b"\x7fELF\x02\x01\x01\x00AI\x02").unwrap();
        std::os::unix::fs::symlink(&image, &link).unwrap();
        let lookup = |path| resolve(&exe, Some(&mount), Some(path));
        assert_eq!(
            lookup(&link).unwrap().unwrap(),
            image.canonicalize().unwrap()
        );
        assert!(
            resolve(&env::current_exe().unwrap(), Some(&mount), Some(&image))
                .unwrap()
                .is_none()
        );
        assert!(resolve(&exe, None, None).unwrap().is_none());
        assert!(lookup(&exe).is_err());
        assert!(lookup(Path::new("relative.AppImage")).is_err());
        fs::write(&image, "another program").unwrap();
        assert!(lookup(&image).is_err());
        fs::remove_file(&image).unwrap();
        assert!(lookup(&image).is_err());
        fs::remove_dir_all(tmp).unwrap();
    }
}
