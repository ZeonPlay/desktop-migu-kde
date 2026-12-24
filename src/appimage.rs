//! The AppImage this program was started from. Its own executable sits on a
//! mount that disappears with it, so only the image has a lasting path.
use std::{
    env,
    path::{Path, PathBuf},
};

pub fn path() -> Option<PathBuf> {
    find(
        &env::current_exe().ok()?,
        Path::new(&env::var_os("APPDIR")?),
        Path::new(&env::var_os("APPIMAGE")?),
    )
}

// Programs started by another AppImage inherit its variables.
fn find(exe: &Path, mount: &Path, image: &Path) -> Option<PathBuf> {
    let inside = exe
        .canonicalize()
        .ok()?
        .starts_with(mount.canonicalize().ok()?);
    let image = image.is_absolute().then(|| image.canonicalize().ok())??;
    (inside && image.is_file()).then_some(image)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    #[test]
    fn only_the_image_around_this_program_counts() {
        let root = env::temp_dir().join(format!("migu-appimage-{}", std::process::id()));
        let mount = root.join("mount");
        fs::create_dir_all(mount.join("usr/bin")).unwrap();
        let exe = mount.join("usr/bin/migu");
        let image = root.join("Migu.AppImage");
        let link = root.join("link");
        fs::write(&exe, "").unwrap();
        fs::write(&image, "").unwrap();
        std::os::unix::fs::symlink(&image, &link).unwrap();
        let expected = image.canonicalize().unwrap();
        assert_eq!(find(&exe, &mount, &image), Some(expected.clone()));
        assert_eq!(find(&exe, &mount, &link), Some(expected));
        let inherited = env::current_exe().unwrap();
        assert_eq!(find(&inherited, &mount, &image), None);
        assert_eq!(find(&exe, &mount, &root.join("gone")), None);
        assert_eq!(find(&exe, &mount, Path::new("Migu.AppImage")), None);
        fs::remove_dir_all(root).unwrap();
    }
}
