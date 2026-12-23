// SPDX-License-Identifier: MPL-2.0
//! "Delete my data" in the uninstaller: which folder it is, whether it may be
//! deleted, and deleting it. When in doubt the data stays.
use crate::{APP, DELETES_DATA, is_versioned, remove_flat_locked};
use maktab_install::install::{Error, Layout};
use maktab_kit::update::{
    closing::{self, CancelGate},
    fs_ops,
    uninstall::{delete_data_folder, same_path, shown},
};
use std::path::{Path, PathBuf};

/// How many files that could not be deleted are named one by one.
const NAMED: usize = 20;

/// The folder for local app data, from both places that say where it is.
pub struct Places {
    /// `%LOCALAPPDATA%`, which whoever started the uninstaller can change.
    set: Option<PathBuf>,
    /// What Windows itself says.
    real: Option<PathBuf>,
}

impl Places {
    pub fn now() -> Self {
        #[cfg(windows)]
        {
            use windows_sys::Win32::UI::Shell::FOLDERID_LocalAppData;
            Self {
                set: std::env::var_os("LOCALAPPDATA").map(PathBuf::from),
                real: maktab_kit::update::uninstall::known_folder(&FOLDERID_LocalAppData),
            }
        }
        #[cfg(not(windows))]
        Self {
            set: None,
            real: None,
        }
    }

    /// The app's data folder. `None` if it is not certain that it holds the
    /// data of the app in `layout` and nothing else.
    fn folder(&self, layout: &Layout) -> Option<PathBuf> {
        let (set, real) = (self.set.as_ref()?, self.real.as_ref()?);
        // Also refuses a path with `..` in it.
        if !same_path(set, real, true) {
            return None;
        }
        let folder = real.join(&layout.app);
        // None of the folders it is in is a link.
        fs_ops::pin_parents(&folder).ok()?;
        let programs = layout.base.canonicalize().ok()?;
        let install = (layout.dir().canonicalize()).unwrap_or_else(|_| programs.join(&layout.app));
        let data = (folder.canonicalize())
            .or_else(|_| real.canonicalize().map(|real| real.join(&layout.app)))
            .ok()?;
        let overlap = |other: &Path| data.starts_with(other) || other.starts_with(&data);
        if overlap(&programs) || overlap(&install) {
            return None;
        }
        #[cfg(windows)]
        if crate::platform::registered_elsewhere(crate::REGISTRY_KEY, &layout.dir()) {
            return None;
        }
        Some(folder)
    }
}

/// The folder to offer to delete, if this app has the choice at all.
pub fn offered(layout: &Layout) -> Option<PathBuf> {
    if DELETES_DATA != "true" || is_versioned() {
        return None;
    }
    Places::now().folder(layout)
}

fn installed(layout: &Layout) -> bool {
    // The second is what an interrupted removal leaves.
    [layout.dir(), layout.removing_dir()]
        .iter()
        .any(|dir| std::fs::symlink_metadata(dir).is_ok())
}

/// How many folders with the app's program in them the removal set aside,
/// because it could not tell that the program is its own.
fn kept_apps(layout: &Layout) -> usize {
    let (prefix, exe) = (
        format!(".{}-kept-", layout.app),
        format!("{}.exe", layout.app),
    );
    std::fs::read_dir(&layout.base).map_or(0, |entries| {
        (entries.flatten())
            .filter(|entry| entry.file_name().to_string_lossy().starts_with(&prefix))
            .filter(|entry| entry.path().join(&exe).exists())
            .count()
    })
}

/// Removes the app and then, if the user ticked it, the data folder the window
/// showed. Returns what there is to tell the user.
pub fn uninstall(
    layout: &Layout,
    ticked: Option<&Path>,
    places: &Places,
    gate: &CancelGate,
    notify: &mut dyn FnMut(&str, bool),
) -> Result<Option<String>, Error> {
    let lock = layout.wait_for_setup_lock(closing::SETUP_WAIT, gate, notify)?;
    let (before, kept) = (installed(layout), kept_apps(layout));
    let notice = remove_flat_locked(layout, &lock, None, gate, notify, || {})?;
    let Some(shown_folder) = ticked else {
        return Ok(notice);
    };
    let folder = shown(shown_folder);
    let told = if places.folder(layout).as_deref() != Some(shown_folder) {
        vec![format!(
            "Your data was kept, because this folder may hold something else: {folder}"
        )]
    } else if installed(layout) || kept_apps(layout) > kept {
        // Also if its program was only set aside: it could still need the data.
        vec![format!(
            "Your data was kept, because {APP} was not removed: {folder}"
        )]
    } else if !before {
        // Such as a second try after only the Installed apps entry stayed.
        vec![format!(
            "Your data was kept, because {APP} was already removed. You can delete this folder yourself: {folder}"
        )]
    } else {
        delete(shown_folder)
    };
    let lines: Vec<_> = notice.into_iter().chain(told).collect();
    Ok((!lines.is_empty()).then(|| lines.join("\n")))
}

fn delete(folder: &Path) -> Vec<String> {
    let done = delete_data_folder(folder);
    let mut lines = Vec::new();
    if !done.kept.is_empty() {
        let kept: Vec<_> = done.kept.iter().map(|path| shown(path)).collect();
        lines.push(format!("Kept: {}", kept.join(", ")));
    }
    for (path, e) in done.left.iter().take(NAMED) {
        lines.push(format!("Unable to delete {}: {e}", shown(path)));
    }
    if done.left.len() > NAMED {
        lines.push(format!("Also not deleted: {}", done.left.len() - NAMED));
    }
    lines
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{APP_AR, localize_runtime_message};
    use maktab_kit::update::owned_tree;
    use std::fs;

    /// `Local\Programs\<App>` with the app, `Local\<App>` with its data.
    struct Pc {
        temp: tempfile::TempDir,
        #[cfg(windows)]
        _registry: maktab_kit::update::uninstall::registry::MemoryRegistryGuard,
    }

    impl Pc {
        fn new() -> Self {
            let pc = Self {
                #[cfg(windows)]
                _registry: maktab_kit::update::uninstall::registry::use_memory_registry(),
                temp: tempfile::tempdir().unwrap(),
            };
            fs::create_dir_all(pc.layout().dir()).unwrap();
            fs::write(pc.layout().exe(), "app").unwrap();
            // The record every installation has of its own files.
            owned_tree::write_manifest(&pc.layout().dir(), owned_tree::DEFAULT_MAX_MANIFEST_BYTES)
                .unwrap();
            fs::create_dir_all(pc.data().join("recovery")).unwrap();
            fs::write(pc.data().join("recovery/1.xlsx"), "unsaved").unwrap();
            fs::write(pc.data().join("mine.txt"), "mine").unwrap();
            pc
        }
        fn local(&self) -> PathBuf {
            self.temp.path().join("Local")
        }
        fn data(&self) -> PathBuf {
            self.local().join(APP)
        }
        fn layout(&self) -> Layout {
            layout(&self.local())
        }
        fn places(&self) -> Places {
            places(&self.local(), &self.local())
        }
        fn mine(&self) -> bool {
            fs::read(self.data().join("mine.txt")).is_ok_and(|text| text == b"mine")
        }
        #[cfg(windows)]
        fn register(&self, dir: &Path) {
            use maktab_kit::update::uninstall::{Value, registry, windows_path};
            registry::write(
                r"Software\Microsoft\Windows\CurrentVersion\Uninstall",
                crate::REGISTRY_KEY,
                &[("InstallLocation", Value::Text(windows_path(dir)))],
            )
            .unwrap();
        }
    }

    fn layout(local: &Path) -> Layout {
        Layout {
            base: local.join("Programs"),
            app: APP.into(),
        }
    }

    fn places(set: &Path, real: &Path) -> Places {
        Places {
            set: Some(set.to_owned()),
            real: Some(real.to_owned()),
        }
    }

    fn run(
        layout: &Layout,
        ticked: Option<&Path>,
        places: &Places,
    ) -> Result<Option<String>, Error> {
        uninstall(layout, ticked, places, &CancelGate::new(), &mut |_, _| {})
    }

    fn link(link: &Path, target: &Path) {
        #[cfg(unix)]
        std::os::unix::fs::symlink(target, link).unwrap();
        #[cfg(windows)]
        assert!(
            maktab_kit::update::command_without_console(Path::new("cmd"))
                .args(["/d", "/c", "mklink", "/J"])
                .args([link, target])
                .status()
                .unwrap()
                .success()
        );
    }

    #[test]
    fn ticked_deletes_the_data_after_the_app() {
        let pc = Pc::new();
        assert_eq!(pc.places().folder(&pc.layout()), Some(pc.data()));
        let told = run(&pc.layout(), Some(&pc.data()), &pc.places()).unwrap();
        assert_eq!(told, None);
        assert!(!pc.layout().dir().exists() && !pc.data().exists());
        assert!(pc.local().exists());
    }

    #[test]
    fn ticked_deletes_the_data_after_finishing_an_interrupted_removal() {
        let pc = Pc::new();
        fs::rename(pc.layout().dir(), pc.layout().removing_dir()).unwrap();
        let told = run(&pc.layout(), Some(&pc.data()), &pc.places()).unwrap();
        assert_eq!(told, None);
        assert!(!pc.layout().removing_dir().exists() && !pc.data().exists());
    }

    #[test]
    fn data_stays_when_the_program_was_only_set_aside() {
        let pc = Pc::new();
        fs::remove_file(pc.layout().dir().join(owned_tree::INSTALL_MANIFEST)).unwrap();
        let told = run(&pc.layout(), Some(&pc.data()), &pc.places())
            .unwrap()
            .unwrap();
        assert!(told.contains("was not removed"), "{told}");
        assert!(kept_apps(&pc.layout()) == 1 && pc.mine());

        // A file of the user's that was set aside is no reason to keep it.
        let pc = Pc::new();
        fs::write(pc.layout().dir().join("notes.txt"), "mine").unwrap();
        let told = run(&pc.layout(), Some(&pc.data()), &pc.places())
            .unwrap()
            .unwrap();
        assert!(told.contains("notes.txt"), "{told}");
        assert!(kept_apps(&pc.layout()) == 0 && !pc.data().exists());
    }

    /// The first try removed the app, but not its Installed apps entry.
    #[test]
    fn data_stays_on_a_second_try_and_the_folder_is_named() {
        let pc = Pc::new();
        #[cfg(windows)]
        pc.register(&pc.layout().dir());
        fs::remove_dir_all(pc.layout().dir()).unwrap();
        let told = run(&pc.layout(), Some(&pc.data()), &pc.places())
            .unwrap()
            .unwrap();
        assert!(told.contains("was already removed"), "{told}");
        assert!(told.ends_with(&shown(&pc.data())), "{told}");
        assert!(pc.mine());
    }

    #[cfg(windows)]
    #[test]
    fn other_ways_to_write_local_app_data_are_the_same_place() {
        use std::os::windows::ffi::{OsStrExt, OsStringExt};
        #[link(name = "kernel32")]
        unsafe extern "system" {
            fn GetShortPathNameW(long: *const u16, short: *mut u16, len: u32) -> u32;
        }
        let short = |path: &Path| {
            let long: Vec<u16> = path.as_os_str().encode_wide().chain([0]).collect();
            let mut short = vec![0_u16; 32768];
            // SAFETY: both buffers live through the call; the length is right.
            let len = unsafe { GetShortPathNameW(long.as_ptr(), short.as_mut_ptr(), 32768) };
            assert!(len > 0 && len < 32768);
            PathBuf::from(std::ffi::OsString::from_wide(&short[..len as usize]))
        };
        for verbatim in [false, true] {
            let pc = Pc::new();
            let long = pc.local().canonicalize().unwrap();
            // The same as the long one if the drive has no short names.
            let set = if verbatim {
                long.clone()
            } else {
                short(&pc.local())
            };
            let real = PathBuf::from(shown(&long));
            let places = places(&set, &real);
            pc.register(&layout(&real).dir());
            let folder = places.folder(&layout(&set));
            assert_eq!(folder, Some(real.join(APP)), "{}", set.display());
            // It ends with a line about the test's bare Installed apps entry.
            run(&layout(&set), folder.as_deref(), &places).unwrap();
            assert!(!pc.layout().dir().exists() && !pc.data().exists());
        }
    }

    #[test]
    fn data_stays_unticked_and_with_a_quiet_uninstall() {
        let pc = Pc::new();
        assert_eq!(run(&pc.layout(), None, &pc.places()).unwrap(), None);
        assert!(!pc.layout().dir().exists() && pc.mine());

        let pc = Pc::new();
        crate::remove_quietly(&pc.layout(), false, 0).unwrap();
        assert!(!pc.layout().dir().exists() && pc.mine());
    }

    #[test]
    fn data_stays_when_the_app_could_not_be_removed() {
        let pc = Pc::new();
        fs::remove_file(pc.layout().exe()).unwrap();
        fs::remove_file(pc.layout().dir().join(owned_tree::INSTALL_MANIFEST)).unwrap();
        fs::write(pc.layout().dir().join("other.txt"), "other").unwrap();
        assert!(run(&pc.layout(), Some(&pc.data()), &pc.places()).is_err());
        assert!(pc.mine());
    }

    /// The uninstaller started with another `%LOCALAPPDATA%`, where a folder
    /// of the user's has the app's name.
    #[test]
    fn a_changed_local_app_data_deletes_nothing() {
        let pc = Pc::new();
        let work = pc.temp.path().join("Work");
        let theirs = work.join(APP);
        fs::create_dir_all(&theirs).unwrap();
        fs::write(theirs.join("mine.txt"), "mine").unwrap();
        #[cfg(windows)]
        pc.register(&pc.layout().dir());
        let up = pc.local().join("..").join("Work");
        for set in [&work, &up] {
            let places = places(set, &pc.local());
            let layout = layout(set);
            assert_eq!(places.folder(&layout), None, "not offered");
            for ticked in [set.join(APP), pc.data()] {
                let told = run(&layout, Some(&ticked), &places).unwrap().unwrap();
                assert!(told.contains("Your data was kept"), "{told}");
            }
            assert_eq!(fs::read(theirs.join("mine.txt")).unwrap(), b"mine");
            assert!(pc.mine() && pc.layout().exe().exists());
        }
        // Even if an app is there and goes.
        fs::create_dir_all(layout(&work).dir()).unwrap();
        fs::write(layout(&work).exe(), "app").unwrap();
        let changed = places(&work, &pc.local());
        let told = run(&layout(&work), Some(&theirs), &changed)
            .unwrap()
            .unwrap();
        assert!(told.contains("may hold something else"), "{told}");
        assert!(!layout(&work).dir().exists());
        assert_eq!(fs::read(theirs.join("mine.txt")).unwrap(), b"mine");
        // The same with `..` in both.
        assert_eq!(places(&up, &up).folder(&layout(&up)), None);
    }

    #[cfg(windows)]
    #[test]
    fn data_stays_while_the_app_is_registered_elsewhere() {
        let pc = Pc::new();
        pc.register(&pc.layout().dir());
        assert_eq!(pc.places().folder(&pc.layout()), Some(pc.data()));
        pc.register(&pc.temp.path().join(r"Elsewhere\Programs").join(APP));
        assert_eq!(pc.places().folder(&pc.layout()), None, "not offered");
        let told = run(&pc.layout(), Some(&pc.data()), &pc.places())
            .unwrap()
            .unwrap();
        assert!(told.contains("may hold something else"), "{told}");
        assert!(!pc.layout().dir().exists() && pc.mine());
    }

    #[test]
    fn data_stays_when_the_programs_folder_leads_into_it() {
        let pc = Pc::new();
        fs::remove_dir_all(pc.layout().base).unwrap();
        fs::create_dir_all(pc.data().join("Other")).unwrap();
        fs::write(pc.data().join("Other/Other.exe"), "other app").unwrap();
        link(&pc.layout().base, &pc.data());
        assert_eq!(pc.places().folder(&pc.layout()), None, "not offered");
        // Whether the uninstall stops at the link or not, all of it stays.
        if let Ok(told) = run(&pc.layout(), Some(&pc.data()), &pc.places()) {
            let told = told.unwrap();
            assert!(told.contains("Your data was kept"), "{told}");
        }
        assert!(pc.mine() && pc.data().join("Other/Other.exe").exists());

        // The programs folder leading to the folder the data folder is in.
        let pc = Pc::new();
        fs::remove_dir_all(pc.layout().base).unwrap();
        link(&pc.layout().base, &pc.local());
        assert_eq!(pc.places().folder(&pc.layout()), None);
    }

    #[test]
    fn a_link_as_the_data_folder_goes_and_what_it_leads_to_stays() {
        let pc = Pc::new();
        let outside = pc.temp.path().join("outside");
        fs::rename(pc.data(), &outside).unwrap();
        link(&pc.data(), &outside);
        let told = run(&pc.layout(), Some(&pc.data()), &pc.places())
            .unwrap()
            .unwrap();
        assert!(
            told.starts_with("Kept: ") && told.contains("outside"),
            "{told}"
        );
        assert!(fs::symlink_metadata(pc.data()).is_err());
        assert_eq!(fs::read(outside.join("mine.txt")).unwrap(), b"mine");
    }

    #[test]
    fn a_file_with_the_folders_name_stays() {
        let pc = Pc::new();
        fs::remove_dir_all(pc.data()).unwrap();
        fs::write(pc.data(), "mine").unwrap();
        let told = run(&pc.layout(), Some(&pc.data()), &pc.places()).unwrap();
        assert!(told.is_some_and(|told| told.contains("Kept: ")));
        assert_eq!(fs::read(pc.data()).unwrap(), b"mine");
    }

    #[test]
    fn every_notice_is_told_in_arabic() {
        for raw in [
            format!("Your data was kept, because {APP} was not removed: X"),
            format!(
                "Your data was kept, because {APP} was already removed. You can delete this folder yourself: X"
            ),
            "Your data was kept, because this folder may hold something else: X".into(),
            "Unable to delete X: busy".into(),
            "Also not deleted: 5".into(),
        ] {
            let told = localize_runtime_message(&raw, APP, APP_AR, true);
            assert!(told.starts_with(|c: char| !c.is_ascii()), "{told}");
            assert_eq!(raw.rsplit(' ').next(), told.rsplit(' ').next());
        }
    }
}
