// SPDX-License-Identifier: MPL-2.0
//! The seven Maktab apps, where each one is installed and how to start it.
//!
//! A sibling app is launched only when its executable is really there: next
//! to this app's executable, then in the per-user install folders the suite
//! installers use (`%LOCALAPPDATA%\Programs\<App>\current\`, then
//! `%LOCALAPPDATA%\Programs\<App>\`). Otherwise the switcher shows it as not
//! installed and opens the suite website.
use std::path::{Path, PathBuf};

/// The suite website, opened for apps that are not installed.
pub const WEBSITE: &str = "https://maktab.hamzalabs.dev";

/// One app of the suite, in switcher order (`Suite.apps` in the `.slint`).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum App {
    Maktab,
    Nosos,
    Jadawel,
    Shara2e7,
    Wathaeq,
    Rosoom,
    Bareed,
}

impl App {
    /// Every app, in switcher order.
    pub const ALL: [App; 7] = [
        App::Maktab,
        App::Nosos,
        App::Jadawel,
        App::Shara2e7,
        App::Wathaeq,
        App::Rosoom,
        App::Bareed,
    ];

    /// This app's row in the switcher: the `TitleBar.app` property.
    pub fn index(self) -> i32 {
        self as i32
    }

    /// The app at a switcher row, as handed to `TitleBar.launch`.
    pub fn from_index(index: i32) -> Option<App> {
        usize::try_from(index)
            .ok()
            .and_then(|i| Self::ALL.get(i).copied())
    }

    /// The English name, also the install folder name.
    pub fn title(self) -> &'static str {
        match self {
            App::Maktab => "Maktab",
            App::Nosos => "Nosos",
            App::Jadawel => "Jadawel",
            App::Shara2e7 => "Shara2e7",
            App::Wathaeq => "Wathaeq",
            App::Rosoom => "Rosoom",
            App::Bareed => "Bareed",
        }
    }

    /// The Arabic name.
    pub fn arabic(self) -> &'static str {
        match self {
            App::Maktab => "مكتب",
            App::Nosos => "نصوص",
            App::Jadawel => "جداول",
            App::Shara2e7 => "شرائح",
            App::Wathaeq => "وثائق",
            App::Rosoom => "رسوم",
            App::Bareed => "بريد",
        }
    }

    /// The executable's file stem in lower case, e.g. `rosoom`.
    pub fn stem(self) -> &'static str {
        match self {
            App::Maktab => "maktab",
            App::Nosos => "nosos",
            App::Jadawel => "jadawel",
            App::Shara2e7 => "shara2e7",
            App::Wathaeq => "wathaeq",
            App::Rosoom => "rosoom",
            App::Bareed => "bareed",
        }
    }

    /// The app's accent from the approved spec (`--accent-<app>`), the same
    /// value as `Accents.<app>` in the `.slint` tokens.
    pub fn accent(self) -> slint::Color {
        let rgb = match self {
            App::Maktab => 0x6d8ef0,
            App::Nosos => 0x2563eb,
            App::Jadawel => 0x10b981,
            App::Shara2e7 => 0xf97316,
            App::Wathaeq => 0xe11d48,
            App::Rosoom => 0x06b6d4,
            App::Bareed => 0x7c3aed,
        };
        slint::Color::from_argb_encoded(0xff00_0000 | rgb)
    }

    /// Executable names to look for: the lower-case stem, then the title
    /// (installers name the file `Bareed.exe`; Windows ignores case anyway).
    fn executables(self) -> Vec<String> {
        let suffix = std::env::consts::EXE_SUFFIX;
        let mut names = vec![format!("{}{suffix}", self.stem())];
        let titled = format!("{}{suffix}", self.title());
        if titled != names[0] {
            names.push(titled);
        }
        names
    }

    /// Where this app may be installed, in search order, given the folder of
    /// the running executable and `%LOCALAPPDATA%` (Windows only).
    pub fn candidates(self, beside: Option<&Path>, local_app_data: Option<&Path>) -> Vec<PathBuf> {
        let mut dirs = Vec::new();
        dirs.extend(beside.map(Path::to_path_buf));
        if let Some(local) = local_app_data {
            let programs = local.join("Programs").join(self.title());
            dirs.push(programs.join("current"));
            dirs.push(programs);
        }
        dirs.iter()
            .flat_map(|dir| self.executables().into_iter().map(move |exe| dir.join(exe)))
            .collect()
    }

    /// The first existing executable of this app on this device.
    pub fn locate(self) -> Option<PathBuf> {
        let beside = std::env::current_exe()
            .ok()
            .and_then(|p| p.parent().map(Path::to_path_buf));
        let local = if cfg!(windows) {
            std::env::var_os("LOCALAPPDATA")
                .map(PathBuf::from)
                .filter(|p| p.is_absolute())
        } else {
            None
        };
        self.candidates(beside.as_deref(), local.as_deref())
            .into_iter()
            .find(|p| p.is_file())
    }
}

/// Which suite apps are on this device, in switcher order: the title bar's
/// `installed` property. The running app always is.
pub fn installed(current: App) -> Vec<bool> {
    App::ALL
        .iter()
        .map(|&app| app == current || app.locate().is_some())
        .collect()
}

/// [`installed`] as a model for the title bar's `installed` property.
pub fn installed_model(current: App) -> slint::ModelRc<bool> {
    slint::ModelRc::new(slint::VecModel::from(installed(current)))
}

/// What picking `app` in the switcher does, without doing it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Launch {
    /// It is the running app: nothing to do.
    Current,
    /// Start this executable.
    Start(PathBuf),
    /// Not installed: open the suite website.
    Website,
}

/// Decide what picking `app` does; `found` is where it was found, if at all.
pub fn plan(current: App, app: App, found: Option<PathBuf>) -> Launch {
    if app == current {
        Launch::Current
    } else {
        found.map_or(Launch::Website, Launch::Start)
    }
}

/// Start a sibling app, or open the suite website when it is not installed.
/// Wire it to the title bar's `launch` callback with the running app.
pub fn launch(current: App, index: i32) {
    let Some(app) = App::from_index(index) else {
        return;
    };
    match plan(current, app, app.locate()) {
        Launch::Current => {}
        Launch::Start(path) => {
            let mut command = std::process::Command::new(&path);
            if let Some(dir) = path.parent() {
                command.current_dir(dir);
            }
            let _ = command.spawn();
        }
        Launch::Website => open_website(),
    }
}

/// Open the suite website in the default browser.
pub fn open_website() {
    let mut command = if cfg!(windows) {
        let mut c = std::process::Command::new("explorer");
        c.arg(WEBSITE);
        c
    } else if cfg!(target_os = "macos") {
        let mut c = std::process::Command::new("open");
        c.arg(WEBSITE);
        c
    } else {
        let mut c = std::process::Command::new("xdg-open");
        c.arg(WEBSITE);
        c
    };
    let _ = command.spawn();
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    fn scratch(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("maktab-kit-{name}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn first_existing(app: App, beside: &Path, local: &Path) -> Option<PathBuf> {
        app.candidates(Some(beside), Some(local))
            .into_iter()
            .find(|p| p.is_file())
    }

    #[test]
    fn seven_apps_in_switcher_order() {
        assert_eq!(App::ALL.len(), 7);
        for (i, app) in App::ALL.iter().enumerate() {
            assert_eq!(app.index(), i as i32);
            assert_eq!(App::from_index(i as i32), Some(*app));
        }
        assert_eq!(App::from_index(-1), None);
        assert_eq!(App::from_index(7), None);
        assert_eq!(
            App::Rosoom.accent(),
            slint::Color::from_rgb_u8(0x06, 0xb6, 0xd4)
        );
    }

    #[test]
    fn search_order_is_beside_then_current_then_programs() {
        let beside = Path::new("app-dir");
        let local = Path::new("local");
        let found = App::Nosos.candidates(Some(beside), Some(local));
        let dirs: Vec<_> = found
            .iter()
            .map(|p| p.parent().unwrap().to_path_buf())
            .collect();
        let programs = local.join("Programs").join("Nosos");
        assert_eq!(dirs[0], beside);
        assert!(dirs.contains(&programs.join("current")));
        assert!(dirs.contains(&programs));
        let first = |d: &Path| dirs.iter().position(|x| x == d).unwrap();
        assert!(first(beside) < first(&programs.join("current")));
        assert!(first(&programs.join("current")) < first(&programs));
        let suffix = std::env::consts::EXE_SUFFIX;
        assert!(found[0].ends_with(format!("nosos{suffix}")));
        assert!(found.iter().any(|p| p.ends_with(format!("Nosos{suffix}"))));
        // Off Windows there is no LOCALAPPDATA: only the folder beside us.
        assert!(
            App::Nosos
                .candidates(Some(beside), None)
                .iter()
                .all(|p| p.starts_with(beside))
        );
    }

    #[test]
    fn discovery_finds_only_real_files() {
        let root = scratch("discovery");
        let (beside, local) = (root.join("bin"), root.join("local"));
        fs::create_dir_all(&beside).unwrap();
        let suffix = std::env::consts::EXE_SUFFIX;
        // Nothing installed yet; a folder with the right name is not an app.
        fs::create_dir_all(
            local
                .join("Programs/Jadawel/current")
                .join(format!("jadawel{suffix}")),
        )
        .unwrap();
        assert_eq!(first_existing(App::Jadawel, &beside, &local), None);
        // The versioned install wins over the older flat one.
        let flat = local
            .join("Programs/Wathaeq")
            .join(format!("wathaeq{suffix}"));
        fs::create_dir_all(flat.parent().unwrap()).unwrap();
        fs::write(&flat, b"").unwrap();
        assert_eq!(
            first_existing(App::Wathaeq, &beside, &local),
            Some(flat.clone())
        );
        let current = local
            .join("Programs/Wathaeq/current")
            .join(format!("wathaeq{suffix}"));
        fs::create_dir_all(current.parent().unwrap()).unwrap();
        fs::write(&current, b"").unwrap();
        assert_eq!(
            first_existing(App::Wathaeq, &beside, &local),
            Some(current.clone())
        );
        // A copy next to the running app wins over both.
        let next = beside.join(format!("wathaeq{suffix}"));
        fs::write(&next, b"").unwrap();
        assert_eq!(
            first_existing(App::Wathaeq, &beside, &local),
            Some(next.clone())
        );
        // The installer's title-case file name is found too.
        let titled = local
            .join("Programs/Bareed/current")
            .join(format!("Bareed{suffix}"));
        fs::create_dir_all(titled.parent().unwrap()).unwrap();
        fs::write(&titled, b"").unwrap();
        let found = first_existing(App::Bareed, &beside, &local).unwrap();
        assert!(found.parent() == titled.parent());
        let _ = fs::remove_dir_all(root);
    }

    #[test]
    fn launch_never_pretends_an_app_is_there() {
        let path = PathBuf::from("x/nosos");
        assert_eq!(plan(App::Rosoom, App::Rosoom, None), Launch::Current);
        assert_eq!(
            plan(App::Rosoom, App::Rosoom, Some(path.clone())),
            Launch::Current
        );
        assert_eq!(plan(App::Rosoom, App::Nosos, None), Launch::Website);
        assert_eq!(
            plan(App::Rosoom, App::Nosos, Some(path.clone())),
            Launch::Start(path)
        );
        let found = installed(App::Shara2e7);
        assert_eq!(found.len(), 7);
        assert!(found[App::Shara2e7.index() as usize]);
    }
}
