// SPDX-License-Identifier: MPL-2.0
//! Lightweight per-user Windows uninstaller (`BareedUninstall.exe` or
//! `uninstall.exe`), powered by `maktab_kit::update::uninstall` and native
//! Windows TaskDialogs (zero Slint/HTTP/TLS dependencies, < 1 MiB).
#![cfg_attr(all(windows, not(test)), windows_subsystem = "windows")]

#[cfg(windows)]
const APP: &str = env!("MAKTAB_UNINSTALL_APP");
#[cfg(windows)]
const APP_AR: &str = env!("MAKTAB_UNINSTALL_APP_AR");
#[cfg(windows)]
const VERSION: &str = env!("MAKTAB_UNINSTALL_VERSION");
#[cfg(windows)]
const URL: &str = env!("MAKTAB_UNINSTALL_URL");
#[cfg(windows)]
const LAYOUT: &str = env!("MAKTAB_UNINSTALL_LAYOUT");
#[cfg(windows)]
const REGISTRY_KEY: &str = env!("MAKTAB_UNINSTALL_REGISTRY_KEY");
#[cfg(windows)]
const UNINSTALLER_NAME: &str = env!("MAKTAB_UNINSTALL_NAME");
#[cfg(windows)]
const PROFILE_SUBPATH: &str = env!("MAKTAB_UNINSTALL_PROFILE_SUBPATH");
#[cfg(windows)]
const APP_CONTAINER: &str = env!("MAKTAB_UNINSTALL_APP_CONTAINER");

fn main() {
    #[cfg(windows)]
    unsafe {
        windows_sys::Win32::System::LibraryLoader::SetDefaultDllDirectories(
            windows_sys::Win32::System::LibraryLoader::LOAD_LIBRARY_SEARCH_SYSTEM32,
        );
    }
    #[cfg(windows)]
    if let Err(e) = windows::start() {
        eprintln!("{APP} uninstall failed. {e}");
        std::process::exit(i32::from(e.exit_code()));
    }
    #[cfg(not(windows))]
    {
        eprintln!(
            "{} uninstaller is for Windows. Elsewhere, quit the app and delete its folder.",
            env!("MAKTAB_UNINSTALL_APP")
        );
        std::process::exit(1);
    }
}

#[cfg(windows)]
mod windows {
    use super::*;
    use maktab_kit::update::{
        closing::CancelGate,
        install_paths::{AppPaths, InstallLayout},
        uninstall::{
            self, AppUninstallConfig, CANCELLED, Done, Plan, Scope, UninstallError, shown,
        },
    };
    use std::{
        env,
        path::{Path, PathBuf},
        sync::{
            Arc, Mutex,
            atomic::{AtomicBool, Ordering},
        },
        time::Duration,
    };
    use windows_sys::Win32::{
        Foundation::{HWND, LPARAM, S_FALSE, S_OK, WPARAM},
        Globalization::GetUserDefaultUILanguage,
        System::LibraryLoader::GetModuleHandleW,
        UI::{Controls::*, WindowsAndMessaging::*},
    };

    fn config() -> AppUninstallConfig {
        if APP.eq_ignore_ascii_case("Bareed") {
            let mut cfg = AppUninstallConfig::bareed(VERSION);
            cfg.url = URL.into();
            cfg.registry_key = REGISTRY_KEY.into();
            cfg.uninstaller_name = UNINSTALLER_NAME.into();
            cfg.app_container = (!APP_CONTAINER.is_empty()).then(|| APP_CONTAINER.into());
            return cfg;
        }
        AppUninstallConfig {
            paths: AppPaths::new(
                APP,
                if LAYOUT == "versioned" {
                    InstallLayout::Versioned
                } else {
                    InstallLayout::Flat
                },
            ),
            version: VERSION.into(),
            publisher: "Hamza Labs".into(),
            url: URL.into(),
            registry_key: REGISTRY_KEY.into(),
            uninstaller_name: UNINSTALLER_NAME.into(),
            worker_prefix: format!("{APP}Uninstall-"),
            app_container: (!APP_CONTAINER.is_empty()).then(|| APP_CONTAINER.into()),
            allowed_profile_names: Vec::new(),
            allowed_profile_tmp_prefix: None,
            extra_program_entries: Vec::new(),
            known_app_files: vec![
                format!("{APP}.exe"),
                UNINSTALLER_NAME.into(),
                ".maktab-manifest".into(),
                ".maktab-version".into(),
            ],
            legacy_doc_hashes: Vec::new(),
        }
    }

    /// Maktab itself: it has no data of its own to offer for deletion, and
    /// people ask what happens to the apps it installed.
    const IS_SUITE: bool = matches!(APP.as_bytes(), b"Maktab");
    const APPS_STAY: &str = "The apps it installed stay on this computer with all your files, and keep updating themselves.";

    fn say(ar: bool, template: &str, arg: &str) -> String {
        let translated = if ar {
            match template {
                "Uninstall {app}" => format!("إزالة {APP_AR}"),
                "Removes {app} from this computer for your account." => {
                    format!("يزيل {APP_AR} من هذا الجهاز لحسابك فقط.")
                }
                APPS_STAY => {
                    "تبقى التطبيقات التي ثبّتها على هذا الجهاز مع كل ملفاتك، وتستمر في تحديث نفسها.".into()
                }
                "{app} was removed. Some files are not ours and were kept: {0}" => {
                    format!("تمت إزالة {APP_AR}. بقيت ملفات لا تخصه: {{0}}")
                }
                "{app} was removed. Your apps are still here." => {
                    format!("تمت إزالة {APP_AR}. تطبيقاتك ما زالت موجودة.")
                }
                "Also delete my mail data" => "حذف مجلد بيانات البريد بالكامل أيضًا".into(),
                "Also delete my app data" => "حذف مجلد بيانات التطبيق بالكامل أيضًا".into(),
                "Everything in {0} (your messages, accounts, settings, and any other files in that folder) stays unless you tick this. If ticked, the entire folder and everything in it will be permanently deleted." => {
                    "يبقى كل ما في المجلد {0} (رسائلك وحساباتك وإعداداتك وأي ملفات أخرى داخله) ما لم تحدد هذا الخيار. عند تحديده سيُحذف المجلد بأكمله وكل ما فيه نهائيًا ولا يمكن التراجع عن ذلك.".into()
                }
                "Everything in {0} (your app data, settings, and any other files in that folder) stays unless you tick this. If ticked, the entire folder and everything in it will be permanently deleted." => {
                    "يبقى كل ما في المجلد {0} (بيانات التطبيق وإعداداته وأي ملفات أخرى داخله) ما لم تحدد هذا الخيار. عند تحديده سيُحذف المجلد بأكمله وكل ما فيه نهائيًا ولا يمكن التراجع عن ذلك.".into()
                }
                "Uninstall" => "إزالة".into(),
                "Close {app} and uninstall" => format!("إغلاق {APP_AR} والإزالة"),
                "{app} is open. Uninstall will close it, so save your work first." => {
                    format!("{APP_AR} مفتوح. ستغلقه الإزالة لإكمال العملية؛ احفظ عملك أولاً.")
                }
                "Removing {app}..." => format!("جارٍ إزالة {APP_AR}..."),
                "{app} was removed. Your data was left in {0}." => {
                    format!("تمت إزالة {APP_AR}. بقيت بياناتك في {{0}}.")
                }
                "{app} and your data were removed." => format!("تمت إزالة {APP_AR} وبياناتك."),
                "Some items could not be removed: {0}" => "تعذّرت إزالة بعض العناصر: {0}".into(),
                "Uninstall didn't finish. {0}" => "لم تكتمل الإزالة. {0}".into(),
                "The way to that folder is a link, and the folder may hold other files. Delete it yourself if you don't need it." => {
                    "المسار إلى هذا المجلد عبارة عن رابط، وقد يحتوي المجلد على ملفات أخرى. احذفه بنفسك إن لم تعد بحاجة إليه.".into()
                }
                "Windows could not show the uninstall window ({0})." => {
                    "تعذّر على Windows عرض نافذة الإزالة ({0}).".into()
                }
                "Some files could not be removed: {0}" => "تعذّرت إزالة بعض الملفات: {0}".into(),
                "another program is using it" => "برنامج آخر يستخدمه".into(),
                "access was denied" => "رُفض الوصول".into(),
                "Unable to delete the attachment viewer's container. {0}" => {
                    "تعذّر حذف حاوية عارض المرفقات. {0}".into()
                }
                "Windows answered {0}." => "أجاب Windows بالرمز {0}.".into(),
                "Bareed could not be taken off the list of installed apps. {0}" => {
                    "تعذّرت إزالة بريد من قائمة التطبيقات المثبتة. {0}".into()
                }
                "Windows could not finish this step." => "تعذّر على Windows إكمال هذه الخطوة.".into(),
                other => other.replace("{app}", APP_AR),
            }
        } else {
            template.replace("{app}", APP)
        };
        translated.replace("{0}", arg)
    }

    fn say_arabic(text: &str, arg: &str) -> String {
        say(true, text, arg)
    }

    fn arabic() -> bool {
        unsafe { GetUserDefaultUILanguage() & 0x03FF == 0x01 }
    }

    fn wide(text: &str) -> Vec<u16> {
        text.encode_utf16().chain([0]).collect()
    }

    pub fn start() -> Result<(), UninstallError> {
        let quiet = env::args_os().skip(1).any(|a| a == "--quiet");
        let result = run_uninstall(quiet);
        if let (Err(e), false) = (&result, quiet) {
            let ar = arabic();
            let text = wide(&say(ar, "Uninstall didn't finish. {0}", e.message()));
            let title = wide(&say(ar, "Uninstall {app}", ""));
            let style = MB_OK | MB_ICONERROR | if ar { MB_RTLREADING | MB_RIGHT } else { 0 };
            unsafe { MessageBoxW(std::ptr::null_mut(), text.as_ptr(), title.as_ptr(), style) };
        }
        result
    }

    fn run_uninstall(quiet: bool) -> Result<(), UninstallError> {
        let cfg = config();
        let words: uninstall::Say = if !quiet && arabic() {
            say_arabic
        } else {
            uninstall::english
        };
        let dir = cfg
            .paths
            .destination()
            .map_err(|e| UninstallError::Other(e.to_string()))?;
        let _ = env::set_current_dir(env::temp_dir());
        let mut plan = Plan::system(cfg.clone(), &dir, PROFILE_SUBPATH)
            .map_err(|e| UninstallError::Other(e.to_string()))?;
        plan.say = words;
        if let Some(code) =
            uninstall::relocate(&cfg, &dir).map_err(|e| UninstallError::Other(plan.reason(&e)))?
        {
            std::process::exit(code);
        }
        let run_once = plan.scope.run_once();
        let result = if quiet {
            // G4: Quiet uninstall uses the exact same `run_with_gate_typed` ->
            // `closing::close_app` path as every other entry point and preserves
            // exit code 7 (`EXIT_CLOSE_MANUALLY`).
            uninstall::run_with_gate_typed(
                &plan,
                &CancelGate::new(),
                Some(Duration::from_secs(90)),
                |_, _| {},
            )
            .map(|d| d.parked)
        } else {
            interactive(&dir, &mut plan).map_err(UninstallError::Other)
        };
        uninstall::leave(
            &cfg.worker_prefix,
            result.as_ref().ok().and_then(|p| p.as_deref()),
            run_once.as_deref(),
        );
        result.map(|_| ())
    }

    const UNINSTALL_BTN: i32 = 100;

    struct Dialog {
        title: Vec<u16>,
        flags: TASKDIALOG_FLAGS,
    }

    impl Dialog {
        fn config(&self, content: &[u16]) -> TASKDIALOGCONFIG {
            let mut config = TASKDIALOGCONFIG {
                cbSize: size_of::<TASKDIALOGCONFIG>() as u32,
                hInstance: unsafe { GetModuleHandleW(std::ptr::null()) },
                dwFlags: self.flags,
                pszWindowTitle: self.title.as_ptr(),
                pszMainInstruction: self.title.as_ptr(),
                pszContent: content.as_ptr(),
                ..Default::default()
            };
            config.Anonymous1.pszMainIcon = 101 as _;
            config
        }

        /// Show how it went, until the user closes it.
        fn last(&self, text: &str, icon: windows_sys::core::PCWSTR) {
            let text = wide(text);
            let mut config = self.config(&text);
            config.dwCommonButtons = TDCBF_CLOSE_BUTTON;
            config.Anonymous1.pszMainIcon = icon;
            config.hInstance = std::ptr::null_mut();
            unsafe {
                TaskDialogIndirect(
                    &config,
                    std::ptr::null_mut(),
                    std::ptr::null_mut(),
                    std::ptr::null_mut(),
                )
            };
        }
    }

    fn interactive(dir: &Path, plan: &mut Plan) -> Result<Option<PathBuf>, String> {
        let ar = arabic();
        let dialog = Dialog {
            title: wide(&say(ar, "Uninstall {app}", "")),
            flags: TDF_ALLOW_DIALOG_CANCELLATION
                | TDF_POSITION_RELATIVE_TO_WINDOW
                | if ar { TDF_RTL_LAYOUT } else { 0 },
        };
        let profile = plan.profile.display().to_string().replace('/', "\\");
        let open = plan.config.paths.is_running(dir);
        let data_warning_key = if APP.eq_ignore_ascii_case("Bareed") {
            "Everything in {0} (your messages, accounts, settings, and any other files in that folder) stays unless you tick this. If ticked, the entire folder and everything in it will be permanently deleted."
        } else {
            "Everything in {0} (your app data, settings, and any other files in that folder) stays unless you tick this. If ticked, the entire folder and everything in it will be permanently deleted."
        };
        let mut content = format!(
            "{}\n\n{}",
            say(ar, "Removes {app} from this computer for your account.", ""),
            if IS_SUITE {
                say(ar, APPS_STAY, "")
            } else {
                say(ar, data_warning_key, &profile)
            },
        );
        if open {
            content = format!(
                "{content}\n\n{}",
                say(
                    ar,
                    "{app} is open. Uninstall will close it, so save your work first.",
                    ""
                )
            );
        }
        let content = wide(&content);
        let label = wide(&say(
            ar,
            if open {
                "Close {app} and uninstall"
            } else {
                "Uninstall"
            },
            "",
        ));
        let verify_key = if APP.eq_ignore_ascii_case("Bareed") {
            "Also delete my mail data"
        } else {
            "Also delete my app data"
        };
        let verify = wide(&say(ar, verify_key, ""));
        let buttons = [TASKDIALOG_BUTTON {
            nButtonID: UNINSTALL_BTN,
            pszButtonText: label.as_ptr(),
        }];
        let mut config = dialog.config(&content);
        config.dwCommonButtons = TDCBF_CANCEL_BUTTON;
        config.cButtons = buttons.len() as u32;
        config.pButtons = buttons.as_ptr();
        config.nDefaultButton = UNINSTALL_BTN;
        if !IS_SUITE {
            config.pszVerificationText = verify.as_ptr();
        }
        let (mut button, mut checked) = (0, 0);
        let hr =
            unsafe { TaskDialogIndirect(&config, &mut button, std::ptr::null_mut(), &mut checked) };
        if hr < 0 {
            return Err(say(
                ar,
                "Windows could not show the uninstall window ({0}).",
                &format!("0x{hr:08X}"),
            ));
        }
        if button != UNINSTALL_BTN {
            return Ok(None);
        }
        plan.delete_data = checked != 0 && !IS_SUITE;
        let empty_plan = Plan {
            config: plan.config.clone(),
            dir: dir.to_owned(),
            scope: Scope::isolated(),
            start_menu: None,
            profile: PathBuf::new(),
            packages: None,
            worker: PathBuf::new(),
            delete_data: false,
            say: uninstall::english,
        };
        let progress = Arc::new(Progress {
            plan: Mutex::new(std::mem::replace(plan, empty_plan)),
            arabic: ar,
            gate: maktab_kit::update::closing::CancelGate::new(),
            done: AtomicBool::new(false),
            result: Mutex::new(None),
        });
        let working = wide(&say(ar, "Removing {app}...", ""));
        let mut config = dialog.config(&working);
        config.dwFlags |= TDF_SHOW_MARQUEE_PROGRESS_BAR;
        config.dwCommonButtons = TDCBF_CANCEL_BUTTON;
        config.pfCallback = Some(progress_callback);
        config.lpCallbackData = Arc::as_ptr(&progress) as isize;
        let hr = unsafe {
            TaskDialogIndirect(
                &config,
                std::ptr::null_mut(),
                std::ptr::null_mut(),
                std::ptr::null_mut(),
            )
        };
        if hr < 0 {
            return Err(say(
                ar,
                "Windows could not show the uninstall window ({0}).",
                &format!("0x{hr:08X}"),
            ));
        }
        let delete_data = progress.plan.lock().unwrap().delete_data;
        let result = progress
            .result
            .lock()
            .unwrap()
            .take()
            .unwrap_or_else(|| Err(CANCELLED.into()));
        let (text, icon, mut done) = match result {
            Err(e) if e == CANCELLED => return Ok(None),
            Err(e) => (
                say(ar, "Uninstall didn't finish. {0}", &e),
                TD_ERROR_ICON,
                None,
            ),
            Ok(done) => {
                let mut text = if IS_SUITE && done.kept.is_empty() {
                    say(ar, "{app} was removed. Your apps are still here.", "")
                } else if IS_SUITE {
                    let kept: Vec<_> = done.kept.iter().map(|p| shown(p)).collect();
                    say(
                        ar,
                        "{app} was removed. Some files are not ours and were kept: {0}",
                        &kept.join("; "),
                    )
                } else if !done.kept.is_empty() {
                    let kept: Vec<_> = done.kept.iter().map(|p| shown(p)).collect();
                    format!(
                        "{}\n\n{}",
                        say(
                            ar,
                            "{app} was removed. Your data was left in {0}.",
                            &kept.join("; ")
                        ),
                        say(
                            ar,
                            "The way to that folder is a link, and the folder may hold other files. Delete it yourself if you don't need it.",
                            ""
                        ),
                    )
                } else if delete_data {
                    say(ar, "{app} and your data were removed.", "")
                } else {
                    say(
                        ar,
                        "{app} was removed. Your data was left in {0}.",
                        &profile,
                    )
                };
                if !done.problems.is_empty() {
                    text = format!(
                        "{text}\n\n{}",
                        say(
                            ar,
                            "Some items could not be removed: {0}",
                            &done.problems.join("; ")
                        )
                    );
                }
                (text, TD_INFORMATION_ICON, Some(done))
            }
        };
        dialog.last(&text, icon);
        // Windows takes the uninstall for finished when its first process
        // ends, so that one stays until the last window is closed.
        if let Some(mut launcher) = done.as_mut().and_then(|done| done.launcher.take()) {
            let (parked, recovery) = launcher.finish();
            let left: Vec<_> = parked.iter().chain(&recovery).map(|p| shown(p)).collect();
            if !left.is_empty() {
                let text = say(ar, "Some items could not be removed: {0}", &left.join("; "));
                dialog.last(&text, TD_INFORMATION_ICON);
            }
        }
        Ok(done.and_then(|done| done.parked))
    }

    struct Progress {
        plan: Mutex<Plan>,
        arabic: bool,
        gate: maktab_kit::update::closing::CancelGate,
        done: AtomicBool,
        result: Mutex<Option<Result<Done, String>>>,
    }

    unsafe extern "system" fn progress_callback(
        hwnd: HWND,
        msg: u32,
        wparam: WPARAM,
        _: LPARAM,
        data: isize,
    ) -> i32 {
        let progress = unsafe { &*(data as *const Progress) };
        match msg as i32 {
            TDN_CREATED => {
                unsafe { SendMessageW(hwnd, TDM_SET_PROGRESS_BAR_MARQUEE as u32, 1, 0) };
                let progress = unsafe {
                    Arc::increment_strong_count(data as *const Progress);
                    Arc::from_raw(data as *const Progress)
                };
                let window = hwnd as isize;
                std::thread::spawn(move || work(progress, window));
            }
            TDN_BUTTON_CLICKED if wparam as i32 == IDCANCEL => {
                if progress.done.load(Ordering::Acquire) {
                    return S_OK;
                }
                // G2/W5: Atomic Preparing -> Cancelled transition; returns false
                // once uninstall::run_with_gate has entered Committing.
                let _ = progress.gate.request_cancel();
                return S_FALSE;
            }
            _ => {}
        }
        S_OK
    }

    fn work(progress: Arc<Progress>, window: isize) {
        let hwnd = window as HWND;
        let ar = progress.arabic;
        let result = {
            let plan = progress.plan.lock().unwrap();
            let mut previous = String::new();
            uninstall::run_with_gate(&plan, &progress.gate, None, |message, can_cancel| {
                unsafe {
                    SendMessageW(
                        hwnd,
                        TDM_ENABLE_BUTTON as u32,
                        IDCANCEL as usize,
                        can_cancel as isize,
                    );
                }
                if previous != message {
                    previous = message.to_owned();
                    let text = wide(&say(ar, message, ""));
                    unsafe {
                        SendMessageW(
                            hwnd,
                            TDM_SET_ELEMENT_TEXT as u32,
                            TDE_CONTENT as usize,
                            text.as_ptr() as isize,
                        );
                    }
                }
            })
        };
        *progress.result.lock().unwrap() = Some(result);
        progress.done.store(true, Ordering::Release);
        unsafe {
            SendMessageW(hwnd, TDM_ENABLE_BUTTON as u32, IDCANCEL as usize, 1);
            PostMessageW(hwnd, TDM_CLICK_BUTTON as u32, IDCANCEL as usize, 0);
        }
    }

    #[cfg(test)]
    mod tests {
        use super::*;

        #[test]
        fn every_uninstall_string_translates_to_arabic() {
            for text in [
                "Uninstall {app}",
                "Removes {app} from this computer for your account.",
                "Also delete my mail data",
                "Also delete my app data",
                "Everything in {0} (your messages, accounts, settings, and any other files in that folder) stays unless you tick this. If ticked, the entire folder and everything in it will be permanently deleted.",
                "Everything in {0} (your app data, settings, and any other files in that folder) stays unless you tick this. If ticked, the entire folder and everything in it will be permanently deleted.",
                APPS_STAY,
                "{app} was removed. Your apps are still here.",
                "{app} was removed. Some files are not ours and were kept: {0}",
                "Uninstall",
                "Close {app} and uninstall",
                "Removing {app}...",
                "Some items could not be removed: {0}",
                "Uninstall didn't finish. {0}",
                "another program is using it",
                "access was denied",
            ] {
                let en = say(false, text, "X");
                let ar = say(true, text, "X");
                assert_ne!(en, ar, "{text}");
                assert_eq!(ar.contains('X'), text.contains("{0}"), "{text}");
            }
            // Ruling #8: both EN and AR text explicitly explain that the entire
            // folder and everything inside it is deleted when ticked.
            let en = say(
                false,
                "Everything in {0} (your messages, accounts, settings, and any other files in that folder) stays unless you tick this. If ticked, the entire folder and everything in it will be permanently deleted.",
                r"C:\Users\u\AppData\Local\Bareed\Desktop",
            );
            let ar = say(
                true,
                "Everything in {0} (your messages, accounts, settings, and any other files in that folder) stays unless you tick this. If ticked, the entire folder and everything in it will be permanently deleted.",
                r"C:\Users\u\AppData\Local\Bareed\Desktop",
            );
            assert!(en.contains("entire folder and everything in it"));
            assert!(ar.contains("المجلد بأكمله وكل ما فيه"));
        }

        #[test]
        fn default_bareed_config_uses_expected_registry_and_container() {
            let cfg = config();
            if APP.eq_ignore_ascii_case("Bareed") {
                assert_eq!(cfg.registry_key, "Bareed");
                assert_eq!(cfg.uninstaller_name, "BareedUninstall.exe");
                assert_eq!(
                    cfg.app_container.as_deref(),
                    Some("hamzalabs.bareed.attachmentviewer")
                );
            }
        }
    }
}
