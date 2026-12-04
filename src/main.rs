#![windows_subsystem = "windows"]
#![allow(dead_code)]
#![allow(unused_imports)]

use slint::{ComponentHandle, Model, ModelRc, VecModel};
use std::cell::RefCell;
use std::collections::{BTreeMap, BTreeSet};
use std::path::PathBuf;
use std::rc::Rc;
use std::sync::{Arc, Mutex};

mod checksum;
mod dialog;
mod engine;
mod deb;
mod initrd;
mod iso;
mod language;
mod language_payload;
mod locale_registry;
mod profile;
mod rsa_sign;
mod scan_cache;
mod squash;
mod types;
mod xz;

use engine::{build_iso, export_package_files, extract_iso, inspect_iso};
use profile::Profile;
use types::{Image, Package, Plan, NFS_AI_PACKAGES};

#[cfg(target_os = "windows")]
mod win32_icon {
    type HWND = *mut std::ffi::c_void;
    type BOOL = i32;
    type LPARAM = isize;
    type WPARAM = usize;
    type LRESULT = isize;
    type HICON = *mut std::ffi::c_void;
    type HMODULE = *mut std::ffi::c_void;

    extern "system" {
        fn GetModuleHandleW(lpModuleName: *const u16) -> HMODULE;
        fn LoadImageW(
            hInst: HMODULE,
            name: *const u16,
            type_: u32,
            cx: i32,
            cy: i32,
            fuLoad: u32,
        ) -> *mut std::ffi::c_void;
        fn LoadIconW(hInstance: HMODULE, lpIconName: *const u16) -> HICON;
        fn EnumWindows(
            lpEnumFunc: unsafe extern "system" fn(HWND, LPARAM) -> BOOL,
            lParam: LPARAM,
        ) -> BOOL;
        fn GetWindowTextW(hWnd: HWND, lpString: *mut u16, nMaxCount: i32) -> i32;
        fn SendMessageW(hWnd: HWND, Msg: u32, wParam: WPARAM, lParam: LPARAM) -> LRESULT;
        fn GetWindowLongW(hWnd: HWND, nIndex: i32) -> i32;
        fn SetWindowLongW(hWnd: HWND, nIndex: i32, dwNewLong: i32) -> i32;
        fn SetWindowPos(
            hWnd: HWND,
            hWndInsertAfter: HWND,
            X: i32,
            Y: i32,
            cx: i32,
            cy: i32,
            uFlags: u32,
        ) -> BOOL;
    }

    #[link(name = "dwmapi")]
    extern "system" {
        fn DwmSetWindowAttribute(
            hwnd: HWND,
            dwAttribute: u32,
            pvAttribute: *const std::ffi::c_void,
            cbAttribute: u32,
        ) -> i32;
    }

    const WM_SETICON: u32 = 0x0080;
    const ICON_SMALL: WPARAM = 0;
    const ICON_BIG: WPARAM = 1;
    const IMAGE_ICON: u32 = 1;
    const LR_DEFAULTSIZE: u32 = 0x0040;
    const LR_SHARED: u32 = 0x8000;
    const GWL_STYLE: i32 = -16;
    const GWL_EXSTYLE: i32 = -20;
    const WS_MINIMIZEBOX: i32 = 0x00020000;
    const WS_SYSMENU: i32 = 0x00080000;
    const WS_EX_TOPMOST: i32 = 0x00000008;
    const WS_EX_APPWINDOW: i32 = 0x00040000;
    const SWP_NOSIZE: u32 = 0x0001;
    const SWP_NOMOVE: u32 = 0x0002;
    const SWP_NOACTIVATE: u32 = 0x0010;
    const SWP_FRAMECHANGED: u32 = 0x0020;

    unsafe extern "system" fn enum_windows_callback(hwnd: HWND, lparam: LPARAM) -> BOOL {
        let mut buffer = [0u16; 512];
        let len = GetWindowTextW(hwnd, buffer.as_mut_ptr(), 512);
        if len > 0 {
            let title = String::from_utf16_lossy(&buffer[..len as usize]);
            if title.contains("ISOLite") {
                let h_icon = lparam as HICON;
                if !h_icon.is_null() {
                    SendMessageW(hwnd, WM_SETICON, ICON_BIG, h_icon as LPARAM);
                    SendMessageW(hwnd, WM_SETICON, ICON_SMALL, h_icon as LPARAM);
                }
                let style = GetWindowLongW(hwnd, GWL_STYLE);
                SetWindowLongW(hwnd, GWL_STYLE, style | WS_MINIMIZEBOX | WS_SYSMENU);
                let ex = GetWindowLongW(hwnd, GWL_EXSTYLE);
                SetWindowLongW(
                    hwnd,
                    GWL_EXSTYLE,
                    (ex & !WS_EX_TOPMOST) | WS_EX_APPWINDOW,
                );
                SetWindowPos(
                    hwnd,
                    -2isize as HWND,
                    0,
                    0,
                    0,
                    0,
                    SWP_NOMOVE | SWP_NOSIZE | SWP_NOACTIVATE | SWP_FRAMECHANGED,
                );
                let preference: u32 = 2; // DWMWCP_ROUND
                let _ = DwmSetWindowAttribute(
                    hwnd,
                    33,
                    &preference as *const u32 as *const std::ffi::c_void,
                    4,
                );
                return 0;
            }
        }
        1
    }

    pub fn apply_taskbar_icon() {
        unsafe {
            let hinst = GetModuleHandleW(std::ptr::null());
            let mut icon = LoadImageW(
                hinst,
                1 as *const u16,
                IMAGE_ICON,
                0,
                0,
                LR_DEFAULTSIZE | LR_SHARED,
            ) as HICON;
            if icon.is_null() {
                icon = LoadIconW(hinst, 1 as *const u16);
            }
            EnumWindows(enum_windows_callback, icon as LPARAM);
        }
    }
}

slint::include_modules!();

fn format_bytes(bytes: u64) -> String {
    if bytes >= 1024 * 1024 * 1024 {
        format!("{:.2} GB", bytes as f64 / (1024.0 * 1024.0 * 1024.0))
    } else if bytes >= 1024 * 1024 {
        format!("{:.1} MB", bytes as f64 / (1024.0 * 1024.0))
    } else if bytes >= 1024 {
        format!("{} KB", bytes / 1024)
    } else {
        format!("{} B", bytes)
    }
}

fn suggested_iso_filename(release: &str) -> String {
    let cleaned: String = release
        .trim()
        .chars()
        .map(|c| {
            if matches!(c, '<' | '>' | ':' | '"' | '/' | '\\' | '|' | '?' | '*') || c.is_control()
            {
                '-'
            } else {
                c
            }
        })
        .collect();
    let trimmed = cleaned.trim_matches([' ', '.']);
    let stem = if trimmed.is_empty() {
        "custom-linux"
    } else {
        trimmed
    };
    if stem.to_ascii_lowercase().ends_with(".iso") {
        stem.to_string()
    } else {
        format!("{stem}.iso")
    }
}

fn format_kib(kib: Option<u64>) -> String {
    match kib {
        Some(k) => {
            if k >= 1024 {
                format!("{:.1} MB", k as f64 / 1024.0)
            } else {
                format!("{} KB", k)
            }
        }
        None => "-".to_string(),
    }
}

fn set_package_removal(
    removals: &mut BTreeSet<String>,
    packages: &[Package],
    name: &str,
    checked: bool,
) {
    if NFS_AI_PACKAGES.contains(&name) {
        for companion in NFS_AI_PACKAGES {
            if checked {
                if packages.iter().any(|pkg| pkg.name == companion && !pkg.protected_package) {
                    removals.insert(companion.into());
                }
            } else {
                removals.remove(companion);
            }
        }
    } else if checked {
        removals.insert(name.into());
    } else {
        removals.remove(name);
    }
}

fn apply_package_filter(
    ui: &MainWindow,
    all_packages: &[Package],
    selected_removals: &BTreeSet<String>,
    replaced_folders: &BTreeMap<String, PathBuf>,
    tab: i32,
    query: &str,
    sort_col: i32,
    sort_asc: bool,
) {
    let q_lower = query.trim().to_lowercase();
    let mut matching: Vec<&Package> = Vec::new();

    for p in all_packages {
        // Tab 0: Tất cả, Tab 1: Ứng dụng bên thứ 3, Tab 2: Gói hệ thống
        let tab_match = match tab {
            1 => !p.protected_package && !p.group.is_empty(),
            2 => p.protected_package || p.group.is_empty(),
            _ => true,
        };

        if !tab_match {
            continue;
        }

        if !q_lower.is_empty() {
            let name_match = p.name.to_lowercase().contains(&q_lower);
            let grp_match = p.group.to_lowercase().contains(&q_lower);
            if !name_match && !grp_match {
                continue;
            }
        }

        matching.push(p);
    }

    // Sort matching packages
    matching.sort_by(|a, b| {
        match sort_col {
            1 => {
                // Size sort
                let sz_a = a.installed_kib.unwrap_or(0);
                let sz_b = b.installed_kib.unwrap_or(0);
                let cmp = sz_a.cmp(&sz_b);
                let res = if sort_asc { cmp } else { cmp.reverse() };
                res.then_with(|| a.name.to_lowercase().cmp(&b.name.to_lowercase()))
            }
            _ => {
                // Name sort
                let cmp = a.name.to_lowercase().cmp(&b.name.to_lowercase());
                if sort_asc {
                    cmp
                } else {
                    cmp.reverse()
                }
            }
        }
    });

    let mut items = Vec::with_capacity(matching.len());
    for p in matching {
        let is_selected = selected_removals.contains(&p.name);
        let rep_opt = replaced_folders.get(&p.name);
        let is_rep = rep_opt.is_some();
        let rep_path = rep_opt
            .map(|pb| pb.display().to_string())
            .unwrap_or_default();

        items.push(PackageItem {
            name: p.name.clone().into(),
            version: p.version.clone().into(),
            group: p.group.clone().into(),
            is_protected: p.protected_package,
            size_str: format_kib(p.installed_kib).into(),
            selected: is_selected,
            is_replaced: is_rep,
            replaced_path: rep_path.into(),
        });
    }

    ui.set_packages(ModelRc::from(Rc::new(VecModel::from(items))));
    ui.set_selected_count(selected_removals.len() as i32);
}

fn update_language_choices(ui: &MainWindow, img: &Image, selected: &BTreeSet<String>, query: &str) {
    let mut catalog = language_payload::catalog(&img.glibc_abi, &img.architecture);
    for locale in &img.supported_locales {
        catalog
            .entry(locale.clone())
            .or_insert((String::new(), locale.clone()));
    }
    let mut entries: Vec<_> = catalog.into_iter().collect();
    entries.sort_by_key(|(code, (_, label))| {
        (!img.supported_locales.contains(code), label.to_lowercase())
    });
    let old = ui
        .get_locale_choices()
        .row_data(ui.get_language_index().max(0) as usize)
        .map(|s| s.to_string())
        .unwrap_or_default();
    let q = query.to_lowercase();
    let mut rows = Vec::new();
    let mut codes = vec![String::new()];
    let mut labels = vec!["Giữ ngôn ngữ gốc".to_string()];
    for (locale, (_, label)) in entries {
        let installed = img.supported_locales.contains(&locale);
        let chosen = selected.contains(&locale);
        if installed || chosen {
            codes.push(locale.clone());
            labels.push(label.clone());
        }
        if q.is_empty() || locale.to_lowercase().contains(&q) || label.to_lowercase().contains(&q) {
            rows.push(LanguageItem {
                locale: locale.into(),
                label: label.into(),
                installed,
                selected: installed || chosen,
            });
        }
    }
    let default = codes
        .iter()
        .position(|s| *s == old)
        .filter(|i| *i > 0)
        .unwrap_or(0);
    ui.set_language_options(ModelRc::from(Rc::new(VecModel::from(rows))));
    ui.set_locale_choices(ModelRc::from(Rc::new(VecModel::from(
        codes
            .into_iter()
            .map(slint::SharedString::from)
            .collect::<Vec<_>>(),
    ))));
    ui.set_locale_labels(ModelRc::from(Rc::new(VecModel::from(
        labels
            .into_iter()
            .map(slint::SharedString::from)
            .collect::<Vec<_>>(),
    ))));
    ui.set_language_index(default as i32);
    ui.set_languages_to_add(selected.len() as i32);
}

fn update_added_packages(ui: &MainWindow, paths: &[PathBuf]) {
    let items: Vec<_> = paths
        .iter()
        .map(|path| {
            let metadata = std::fs::metadata(path).ok().filter(|m| m.is_file());
            let name = path.file_name().unwrap_or_default().to_string_lossy();
            AddedPackageItem {
                name: name.as_ref().into(),
                file_name: name.as_ref().into(),
                size_str: metadata
                    .as_ref()
                    .map_or_else(|| "—".to_string(), |m| format_bytes(m.len()))
                    .into(),
                path: path.display().to_string().into(),
                status: if metadata.is_some() {
                    "Hợp lệ"
                } else {
                    "Thiếu tệp"
                }
                .into(),
            }
        })
        .collect();
    ui.set_added_packages(ModelRc::from(Rc::new(VecModel::from(items))));
}

fn report_profile(ui: &MainWindow, message: &str) {
    let mut log = ui.get_log_text().to_string();
    log += &format!("{message}\n");
    ui.set_log_text(log.into());
    ui.set_status_bar_text(message.into());
}

fn apply_profile_inputs(
    ui: &MainWindow,
    saved: &Profile,
    staged_debs: &mut Vec<PathBuf>,
    signing_key: &mut Option<PathBuf>,
    branding_dir: &mut Option<PathBuf>,
) {
    staged_debs.clone_from(&saved.debs);
    update_added_packages(ui, staged_debs);
    ui.set_language_deb_count(saved.language_debs.len() as i32);
    ui.set_language_deb_paths(
        saved
            .language_debs
            .iter()
            .map(|path| path.to_string_lossy())
            .collect::<Vec<_>>()
            .join("\n")
            .into(),
    );
    signing_key.clone_from(&saved.signing_key);
    ui.set_has_signing_key(signing_key.is_some());
    ui.set_signing_key_text(
        signing_key.as_deref().map_or_else(
            || "Không ký lại (giữ chữ ký gốc)".into(),
            |path| {
                path.file_name()
                    .unwrap_or_default()
                    .to_string_lossy()
                    .as_ref()
                    .into()
            },
        ),
    );
    branding_dir.clone_from(&saved.branding_dir);
    ui.set_has_branding_dir(branding_dir.is_some());
    ui.set_branding_dir_text(
        branding_dir.as_deref().map_or_else(
            || "Không dùng (giữ ảnh gốc)".into(),
            |path| {
                path.file_name()
                    .unwrap_or_default()
                    .to_string_lossy()
                    .as_ref()
                    .into()
            },
        ),
    );
}

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let args: Vec<String> = std::env::args().collect();

    if args.get(1).is_some_and(|s| s == "--help" || s == "-h") {
        println!("ISOLite\ninspect <input.iso>\nextract <input.iso> <folder>\nbuild <input.iso> <output.iso> [--locale vi_VN.UTF-8] [--default-locale vi_VN.UTF-8] [--remove package] [--deb file.deb] [--language-deb file.deb] [--branding folder] [--sign-key private.pem]");
        return Ok(());
    }
    // CLI Mode
    if args.len() >= 3 {
        let cmd = &args[1];
        if cmd == "inspect" && args.len() == 3 {
            let p = PathBuf::from(&args[2]);
            let img = inspect_iso(&p, |msg| eprintln!("{}", msg))?;
            println!("Release: {}", img.release);
            println!(
                "Root filesystem: {} (offset {})",
                img.squash_iso_path, img.squash_offset
            );
            for path in [
                "usr/lib/os-release",
                "etc/debian_version",
                "etc/apt/sources.list",
            ] {
                if let Some(bytes) = squash::reader::read_squash_file(&p, img.squash_offset, path) {
                    println!("--- {} ---\n{}", path, String::from_utf8_lossy(&bytes));
                }
            }
            for p in &img.packages {
                println!(
                    "{}\t{}\t{}\t{}\t{}",
                    p.name,
                    p.version,
                    if p.protected_package {
                        "protected"
                    } else {
                        "selectable"
                    },
                    p.installed_kib
                        .map(|k| k.to_string())
                        .unwrap_or_else(|| "-".to_string()),
                    p.group
                );
            }
            return Ok(());
        }

        if cmd == "extract" && args.len() == 4 {
            let iso = PathBuf::from(&args[2]);
            let out = PathBuf::from(&args[3]);
            extract_iso(&iso, &out, |msg| eprintln!("{}", msg))?;
            return Ok(());
        }

        if cmd == "build" && args.len() >= 4 {
            let iso = PathBuf::from(&args[2]);
            let out = PathBuf::from(&args[3]);
            let img = inspect_iso(&iso, |msg| eprintln!("{}", msg))?;
            let orig = img.release.clone();
            let mut plan = Plan {
                image: img,
                original_release: orig,
                remove: BTreeSet::new(),
                debs: Vec::new(),
                locales: Vec::new(),
                default_locale: None,
                language_debs: Vec::new(),
                clean_flatpak: false,
                remove_updatepool_office: true,
                replaced_folders: BTreeMap::new(),
                signing_key: None,
                branding_dir: None,
            };

            let mut i = 4;
            while i < args.len() {
                match args[i].as_str() {
                    "--locale" | "--default-locale" | "--language-deb" => {
                        let value = args.get(i + 1).ok_or("Thiếu giá trị tùy chọn ngôn ngữ")?;
                        match args[i].as_str() {
                            "--locale" => plan.locales.push(value.clone()),
                            "--default-locale" => plan.default_locale = Some(value.clone()),
                            _ => plan.language_debs.push(PathBuf::from(value)),
                        }
                        i += 1;
                    }
                    "--clean-flatpak" => plan.clean_flatpak = true,
                    "--keep-updatepool-office" => plan.remove_updatepool_office = false,
                    "--release" => {
                        if i + 1 < args.len() {
                            plan.image.release = args[i + 1].clone();
                            i += 1;
                        }
                    }
                    "--remove" => {
                        if i + 1 < args.len() {
                            plan.remove.insert(args[i + 1].clone());
                            i += 1;
                        }
                    }
                    "--deb" => {
                        let value = args.get(i + 1).ok_or("Thiếu đường dẫn gói Debian (.deb)")?;
                        plan.debs.push(PathBuf::from(value));
                        i += 1;
                    }
                    "--sign-key" => {
                        let value = args.get(i + 1).ok_or("Thiếu đường dẫn tệp khóa RSA (.pem)")?;
                        plan.signing_key = Some(PathBuf::from(value));
                        i += 1;
                    }
                    "--branding" => {
                        let value = args.get(i + 1).ok_or("Thiếu đường dẫn thư mục ảnh branding")?;
                        plan.branding_dir = Some(PathBuf::from(value));
                        i += 1;
                    }
                    _ => return Err(format!("Tùy chọn không hỗ trợ: {}", args[i]).into()),
                }
                i += 1;
            }

            build_iso(
                &plan,
                &out,
                |msg| eprintln!("{}", msg),
                |pct, msg| eprintln!("[{}%] {}", pct, msg),
            )?;
            return Ok(());
        }
    }

    // GUI Mode (Slint 1.18)
    let main_window = MainWindow::new()?;
    let ui_handle = main_window.as_weak();

    let current_image = Arc::new(Mutex::new(Option::<Image>::None));
    let staged_debs = Arc::new(Mutex::new(Vec::<PathBuf>::new()));
    let all_packages = Arc::new(Mutex::new(Vec::<Package>::new()));
    let selected_removals = Arc::new(Mutex::new(BTreeSet::<String>::new()));
    let selected_languages = Arc::new(Mutex::new(BTreeSet::<String>::new()));
    let replaced_folders = Arc::new(Mutex::new(BTreeMap::<String, PathBuf>::new()));
    let signing_key = Arc::new(Mutex::new(Option::<PathBuf>::None));
    let branding_dir = Arc::new(Mutex::new(Option::<PathBuf>::None));
    if PathBuf::from("branding_edit").is_dir() {
        main_window.set_has_default_branding_dir(true);
    }
    let sort_column = Arc::new(Mutex::new(0i32));
    let sort_ascending = Arc::new(Mutex::new(true));
    let profile_path = std::env::current_exe()?.with_file_name(".isolite-profile.xml");
    // 1. Open ISO
    let open_iso = {
        let ui_weak = ui_handle.clone();
        let current_image = current_image.clone();
        let all_packages = all_packages.clone();
        let selected_removals = selected_removals.clone();
        let selected_languages = selected_languages.clone();
        let replaced_folders = replaced_folders.clone();
        let staged_debs = staged_debs.clone();
        let signing_key = signing_key.clone();
        let branding_dir = branding_dir.clone();
        let sort_column = sort_column.clone();
        let sort_ascending = sort_ascending.clone();
        move |file_path: PathBuf, profile: Option<Profile>| {
            let ui_weak = ui_weak.clone();
            let current_image = current_image.clone();
            let all_packages = all_packages.clone();
            let selected_removals = selected_removals.clone();
            let selected_languages = selected_languages.clone();
            let replaced_folders = replaced_folders.clone();
            let staged_debs = staged_debs.clone();
            let signing_key = signing_key.clone();
            let branding_dir = branding_dir.clone();
            let sort_column = sort_column.clone();
            let sort_ascending = sort_ascending.clone();

            if let Some(ui) = ui_weak.upgrade() {
                ui.set_is_loading_iso(true);
                ui.set_status_bar_text("Đang đọc và phân tích cấu trúc tệp ISO...".into());
                let mut log = ui.get_log_text().to_string();
                log += &format!("\n▶ Đang mở tệp ISO: {}\n", file_path.display());
                ui.set_log_text(log.into());
            }

            std::thread::spawn(move || {
                let log_cb = {
                    let ui_weak = ui_weak.clone();
                    move |msg: &str| {
                        let msg_string = msg.to_string();
                        let ui_weak = ui_weak.clone();
                        let _ = slint::invoke_from_event_loop(move || {
                            if let Some(ui) = ui_weak.upgrade() {
                                let mut cur_log = ui.get_log_text().to_string();
                                cur_log += &format!("{}\n", msg_string);
                                ui.set_log_text(cur_log.into());
                                ui.set_status_bar_text(msg_string.into());
                            }
                        });
                    }
                };

                match inspect_iso(&file_path, log_cb) {
                    Ok(img) => {
                        let mut skipped = Vec::new();
                        let mut removals = BTreeSet::new();
                        let mut replacements = BTreeMap::new();
                        let mut languages = BTreeSet::new();
                        let mut missing = Vec::new();
                        if let Some(saved) = &profile {
                            missing.extend(
                                saved.debs.iter()
                                    .chain(&saved.language_debs)
                                    .chain(&saved.signing_key)
                                    .filter(|path| !path.is_file())
                                    .chain(
                                        saved.replacements.iter().map(|item| &item.folder)
                                            .chain(&saved.branding_dir)
                                            .filter(|path| !path.is_dir()),
                                    )
                                    .map(|path| path.display().to_string()),
                            );
                            for package in &saved.removals {
                                if img
                                    .packages
                                    .iter()
                                    .any(|pkg| pkg.name == *package && !pkg.protected_package)
                                {
                                    set_package_removal(&mut removals, &img.packages, package, true);
                                } else {
                                    skipped.push(format!("Gỡ gói: {package}"));
                                }
                            }
                            for replacement in &saved.replacements {
                                if img
                                    .packages
                                    .iter()
                                    .any(|pkg| pkg.name == replacement.package)
                                {
                                    replacements.insert(
                                        replacement.package.clone(),
                                        replacement.folder.clone(),
                                    );
                                } else {
                                    skipped
                                        .push(format!("Thay tệp của gói: {}", replacement.package));
                                }
                            }
                            let catalog =
                                language_payload::catalog(&img.glibc_abi, &img.architecture);
                            for locale in &saved.locales {
                                if !img.supported_locales.contains(locale) {
                                    if catalog.contains_key(locale) {
                                        languages.insert(locale.clone());
                                    } else {
                                        skipped.push(format!("Thêm ngôn ngữ: {locale}"));
                                    }
                                }
                            }
                        }
                        let _ = slint::invoke_from_event_loop(move || {
                            if let Some(ui) = ui_weak.upgrade() {
                                *all_packages.lock().unwrap() = img.packages.clone();
                                *selected_removals.lock().unwrap() = removals;
                                *replaced_folders.lock().unwrap() = replacements;
                                *sort_column.lock().unwrap() = 0;
                                *sort_ascending.lock().unwrap() = true;
                                *selected_languages.lock().unwrap() = languages.clone();
                                let has_flatpak = img.has_flatpak;
                                ui.set_is_loading_iso(false);
                                ui.set_iso_loaded(true);
                                ui.set_iso_path_text(img.path.display().to_string().into());
                                ui.set_iso_release_text(
                                    profile
                                        .as_ref()
                                        .map_or(&img.release, |saved| &saved.release)
                                        .as_str()
                                        .into(),
                                );
                                ui.set_iso_distro_badge(img.distro_name.as_str().into());
                                ui.set_language_search("".into());
                                ui.set_language_index(0);
                                update_language_choices(&ui, &img, &languages, "");
                                ui.set_can_clean_flatpak(has_flatpak);
                                ui.set_clean_flatpak(
                                    has_flatpak
                                        && profile
                                            .as_ref()
                                            .is_some_and(|saved| saved.clean_flatpak),
                                );
                                ui.set_flatpak_savings(format_bytes(img.flatpak_bytes).into());
                                ui.set_remove_updatepool_office(
                                    profile
                                        .as_ref()
                                        .is_none_or(|saved| saved.remove_updatepool_office),
                                );
                                if let Some(saved) = &profile {
                                    apply_profile_inputs(
                                        &ui,
                                        saved,
                                        &mut staged_debs.lock().unwrap(),
                                        &mut signing_key.lock().unwrap(),
                                        &mut branding_dir.lock().unwrap(),
                                    );
                                }
                                if let Some(locale) = profile
                                    .as_ref()
                                    .and_then(|saved| saved.default_locale.as_ref())
                                {
                                    if let Some(index) = ui
                                        .get_locale_choices()
                                        .iter()
                                        .position(|code| code.as_str() == locale)
                                    {
                                        ui.set_language_index(index as i32);
                                    } else {
                                        skipped.push(format!("Giao diện mặc định: {locale}"));
                                    }
                                }
                                ui.set_package_tab(1);
                                ui.set_search_text("".into());
                                ui.set_sort_column(0);
                                ui.set_sort_ascending(true);

                                let pkgs = all_packages.lock().unwrap();
                                let removals = selected_removals.lock().unwrap();
                                let reps = replaced_folders.lock().unwrap();
                                apply_package_filter(&ui, &pkgs, &removals, &reps, 1, "", 0, true);
                                *current_image.lock().unwrap() = Some(img);
                                if !skipped.is_empty() {
                                    report_profile(
                                        &ui,
                                        &format!(
                                            "ISO không hỗ trợ một số mục trong cấu hình XML.\n{}",
                                            skipped.join("\n")
                                        ),
                                    );
                                } else if profile.is_some() {
                                    report_profile(
                                        &ui,
                                        "Đã khôi phục các lựa chọn từ cấu hình XML.",
                                    );
                                } else {
                                    ui.set_status_bar_text(
                                        "Đã nạp ảnh ISO hoàn tất. Sẵn sàng tùy biến.".into(),
                                    );
                                }
                                if !missing.is_empty() {
                                    report_profile(&ui, &format!(
                                        "Không tìm thấy đường dẫn trong cấu hình XML:\n{}",
                                        missing.join("\n")
                                    ));
                                }
                                if !skipped.is_empty() || !missing.is_empty() {
                                    ui.set_status_bar_text(
                                        "Đã nạp XML. Xem nhật ký để kiểm tra các mục cần xử lý.".into(),
                                    );
                                }
                            }
                        });
                    }
                    Err(e) => {
                        let _ = slint::invoke_from_event_loop(move || {
                            if let Some(ui) = ui_weak.upgrade() {
                                ui.set_is_loading_iso(false);
                                let mut cur_log = ui.get_log_text().to_string();
                                cur_log += &format!("❌ Lỗi nạp ISO: {}\n", e);
                                ui.set_log_text(cur_log.into());
                                ui.set_status_bar_text(format!("Lỗi: {}", e).into());
                            }
                        });
                    }
                }
            });
        }
    };
    main_window.on_open_iso_clicked({
        let open_iso = open_iso.clone();
        move || {
            if let Some(path) = dialog::FileDialog::new()
                .add_filter("Ảnh đĩa ISO", &["iso"])
                .pick_file()
            {
                open_iso(path, None);
            }
        }
    });

    {
        let open_iso = open_iso.clone();
        let ui_weak = ui_handle.clone();
        main_window.on_import_profile_clicked(move || {
            let Some(ui) = ui_weak.upgrade() else {
                return;
            };
            if ui.get_is_loading_iso() || ui.get_is_building() {
                return;
            }
            let Some(path) = dialog::FileDialog::new()
                .set_title("Nhập cấu hình XML")
                .add_filter("Cấu hình XML", &["xml"])
                .pick_file()
            else {
                return;
            };
            let error = match Profile::load(&path) {
                Ok(Some(saved)) => {
                    report_profile(&ui, &format!("Đang nhập cấu hình XML: {}", path.display()));
                    open_iso(saved.iso.clone(), Some(saved));
                    return;
                }
                Ok(None) => "Không tìm thấy tệp.".to_string(),
                Err(err) => err.to_string(),
            };
            let message = format!("Không nhập được cấu hình XML {}: {error}", path.display());
            report_profile(&ui, &message);
            dialog::alert_error("Lỗi nhập XML", &message);
        });
    }

    match Profile::load(&profile_path) {
        Ok(Some(saved)) => open_iso(saved.iso.clone(), Some(saved)),
        Ok(None) => {}
        Err(err) => report_profile(
            &main_window,
            &format!(
                "Không đọc được cấu hình XML {}: {err}",
                profile_path.display()
            ),
        ),
    }

    // 2. Extract ISO
    {
        let ui_weak = ui_handle.clone();
        let current_image = current_image.clone();
        main_window.on_extract_iso_clicked(move || {
            let cur = current_image.lock().unwrap().clone();
            if let Some(img) = cur {
                let dir_opt = dialog::FileDialog::new().pick_folder();
                if let Some(dest_dir) = dir_opt {
                    let ui_weak = ui_weak.clone();
                    std::thread::spawn(move || {
                        let log_cb = {
                            let ui_weak = ui_weak.clone();
                            move |msg: &str| {
                                let msg_str = msg.to_string();
                                let ui_weak = ui_weak.clone();
                                let _ = slint::invoke_from_event_loop(move || {
                                    if let Some(ui) = ui_weak.upgrade() {
                                        let mut cur_log = ui.get_log_text().to_string();
                                        cur_log += &format!("{}\n", msg_str);
                                        ui.set_log_text(cur_log.into());
                                        ui.set_status_bar_text(msg_str.into());
                                    }
                                });
                            }
                        };
                        let _ = extract_iso(&img.path, &dest_dir, log_cb);
                    });
                }
            }
        });
    }

    // 3. Add Deb/Pkg
    {
        let ui_weak = ui_handle.clone();
        let staged_debs = staged_debs.clone();
        main_window.on_add_deb_clicked(move || {
            let files = dialog::FileDialog::new()
                .add_filter("Gói Debian", &["deb"])
                .pick_files();

            if let Some(paths) = files {
                let mut debs = staged_debs.lock().unwrap();
                debs.extend(paths);
                if let Some(ui) = ui_weak.upgrade() {
                    update_added_packages(&ui, &debs);
                    ui.set_status_bar_text("Đã thêm gói vào danh sách nhúng.".into());
                }
            }
        });
    }

    // 4. Remove Deb
    {
        let ui_weak = ui_handle.clone();
        let staged_debs = staged_debs.clone();
        main_window.on_remove_deb_clicked(move |idx| {
            let mut debs = staged_debs.lock().unwrap();
            let index = idx as usize;
            if index < debs.len() {
                debs.remove(index);
            }
            if let Some(ui) = ui_weak.upgrade() {
                update_added_packages(&ui, &debs);
            }
        });
    }

    // 5. Clear Debs
    {
        let ui_weak = ui_handle.clone();
        let staged_debs = staged_debs.clone();
        main_window.on_clear_debs_clicked(move || {
            staged_debs.lock().unwrap().clear();
            if let Some(ui) = ui_weak.upgrade() {
                update_added_packages(&ui, &[]);
            }
        });
    }

    // Filter packages (tabs & search query)
    {
        let ui_weak = ui_handle.clone();
        let all_packages = all_packages.clone();
        let selected_removals = selected_removals.clone();
        let replaced_folders = replaced_folders.clone();
        let sort_column = sort_column.clone();
        let sort_ascending = sort_ascending.clone();
        main_window.on_filter_packages(move |tab, query| {
            if let Some(ui) = ui_weak.upgrade() {
                let pkgs = all_packages.lock().unwrap();
                let removals = selected_removals.lock().unwrap();
                let reps = replaced_folders.lock().unwrap();
                let sc = *sort_column.lock().unwrap();
                let sa = *sort_ascending.lock().unwrap();
                apply_package_filter(&ui, &pkgs, &removals, &reps, tab, &query, sc, sa);
            }
        });
    }

    // Sort packages
    {
        let ui_weak = ui_handle.clone();
        let all_packages = all_packages.clone();
        let selected_removals = selected_removals.clone();
        let replaced_folders = replaced_folders.clone();
        let sort_column = sort_column.clone();
        let sort_ascending = sort_ascending.clone();
        main_window.on_sort_packages(move |col| {
            if let Some(ui) = ui_weak.upgrade() {
                let mut c = sort_column.lock().unwrap();
                let mut a = sort_ascending.lock().unwrap();
                if *c == col {
                    *a = !*a;
                } else {
                    *c = col;
                    *a = true;
                }
                ui.set_sort_column(*c);
                ui.set_sort_ascending(*a);
                let pkgs = all_packages.lock().unwrap();
                let removals = selected_removals.lock().unwrap();
                let reps = replaced_folders.lock().unwrap();
                apply_package_filter(
                    &ui,
                    &pkgs,
                    &removals,
                    &reps,
                    ui.get_package_tab(),
                    &ui.get_search_text(),
                    *c,
                    *a,
                );
            }
        });
    }

    // 6. Package Toggled
    {
        let ui_weak = ui_handle.clone();
        let all_packages = all_packages.clone();
        let selected_removals = selected_removals.clone();
        let replaced_folders = replaced_folders.clone();
        let sort_column = sort_column.clone();
        let sort_ascending = sort_ascending.clone();
        main_window.on_package_toggled(move |idx, checked| {
            if let Some(ui) = ui_weak.upgrade() {
                let model = ui.get_packages();
                let index = idx as usize;
                if let Some(item) = model.row_data(index) {
                    if !item.is_protected {
                        let pkgs = all_packages.lock().unwrap();
                        let mut removals = selected_removals.lock().unwrap();
                        set_package_removal(&mut removals, &pkgs, item.name.as_str(), checked);
                        let reps = replaced_folders.lock().unwrap();
                        let sc = *sort_column.lock().unwrap();
                        let sa = *sort_ascending.lock().unwrap();
                        apply_package_filter(
                            &ui,
                            &pkgs,
                            &removals,
                            &reps,
                            ui.get_package_tab(),
                            &ui.get_search_text(),
                            sc,
                            sa,
                        );
                    }
                }
            }
        });
    }

    // 7. Select all packages
    {
        let ui_weak = ui_handle.clone();
        let all_packages = all_packages.clone();
        let selected_removals = selected_removals.clone();
        let replaced_folders = replaced_folders.clone();
        let sort_column = sort_column.clone();
        let sort_ascending = sort_ascending.clone();
        main_window.on_select_all_packages(move |checked| {
            if let Some(ui) = ui_weak.upgrade() {
                let model = ui.get_packages();
                let pkgs = all_packages.lock().unwrap();
                let mut removals = selected_removals.lock().unwrap();
                for item in model.iter().filter(|item| !item.is_protected) {
                    set_package_removal(&mut removals, &pkgs, item.name.as_str(), checked);
                }
                let reps = replaced_folders.lock().unwrap();
                let sc = *sort_column.lock().unwrap();
                let sa = *sort_ascending.lock().unwrap();
                apply_package_filter(
                    &ui,
                    &pkgs,
                    &removals,
                    &reps,
                    ui.get_package_tab(),
                    &ui.get_search_text(),
                    sc,
                    sa,
                );
            }
        });
    }

    // Replace package with folder
    {
        let ui_weak = ui_handle.clone();
        let current_image = current_image.clone();
        let all_packages = all_packages.clone();
        let selected_removals = selected_removals.clone();
        let replaced_folders = replaced_folders.clone();
        let sort_column = sort_column.clone();
        let sort_ascending = sort_ascending.clone();
        main_window.on_replace_package_clicked(move |pkg_name| {
            let pkg_str = pkg_name.to_string();
            let cur_img = current_image.lock().unwrap().clone();
            let Some(img) = cur_img else {
                return;
            };
            let dir_opt = dialog::FileDialog::new()
                .set_title(&format!(
                    "Chọn thư mục chứa tệp thay thế cho gói {}",
                    pkg_str
                ))
                .pick_folder();
            if let Some(dir) = dir_opt {
                match engine::validate_package_replacement(&img, &pkg_str, &dir) {
                    Ok(matched) => {
                        {
                            let mut reps = replaced_folders.lock().unwrap();
                            reps.insert(pkg_str.clone(), dir.clone());
                        }
                        if let Some(ui) = ui_weak.upgrade() {
                            let pkgs = all_packages.lock().unwrap();
                            let removals = selected_removals.lock().unwrap();
                            let reps = replaced_folders.lock().unwrap();
                            let sc = *sort_column.lock().unwrap();
                            let sa = *sort_ascending.lock().unwrap();
                            apply_package_filter(
                                &ui,
                                &pkgs,
                                &removals,
                                &reps,
                                ui.get_package_tab(),
                                &ui.get_search_text(),
                                sc,
                                sa,
                            );
                            let mut cur_log = ui.get_log_text().to_string();
                            cur_log += &format!(
                                "Đã đặt thư mục thay thế cho {} ({} tệp khớp): {}\n",
                                pkg_str,
                                matched,
                                dir.display()
                            );
                            ui.set_log_text(cur_log.into());
                            ui.set_status_bar_text(
                                format!("Đã gán thư mục thay thế cho gói {}", pkg_str).into(),
                            );
                        }
                    }
                    Err(err) => {
                        dialog::alert_error("Đường dẫn thay thế không hợp lệ", &err);
                        if let Some(ui) = ui_weak.upgrade() {
                            let mut cur_log = ui.get_log_text().to_string();
                            cur_log += &format!("❌ {}\n", err);
                            ui.set_log_text(cur_log.into());
                            ui.set_status_bar_text(format!("Sai đường dẫn gói {}", pkg_str).into());
                        }
                    }
                }
            }
        });
    }

    // Reset package replacement
    {
        let ui_weak = ui_handle.clone();
        let all_packages = all_packages.clone();
        let selected_removals = selected_removals.clone();
        let replaced_folders = replaced_folders.clone();
        let sort_column = sort_column.clone();
        let sort_ascending = sort_ascending.clone();
        main_window.on_reset_package_clicked(move |pkg_name| {
            let pkg_str = pkg_name.to_string();
            {
                let mut reps = replaced_folders.lock().unwrap();
                reps.remove(&pkg_str);
            }
            if let Some(ui) = ui_weak.upgrade() {
                let pkgs = all_packages.lock().unwrap();
                let removals = selected_removals.lock().unwrap();
                let reps = replaced_folders.lock().unwrap();
                let sc = *sort_column.lock().unwrap();
                let sa = *sort_ascending.lock().unwrap();
                apply_package_filter(
                    &ui,
                    &pkgs,
                    &removals,
                    &reps,
                    ui.get_package_tab(),
                    &ui.get_search_text(),
                    sc,
                    sa,
                );
                let mut cur_log = ui.get_log_text().to_string();
                cur_log += &format!("Đã hủy thay thế cho gói {}\n", pkg_str);
                ui.set_log_text(cur_log.into());
                ui.set_status_bar_text(format!("Đã hủy thay thế cho gói {}", pkg_str).into());
            }
        });
    }

    // 8. Export Package Files
    {
        let ui_weak = ui_handle.clone();
        let current_image = current_image.clone();
        main_window.on_export_package_clicked(move |pkg_name| {
            let cur = current_image.lock().unwrap().clone();
            if let Some(img) = cur {
                let dest_opt = dialog::FileDialog::new().pick_folder();
                if let Some(dest_dir) = dest_opt {
                    let ui_weak = ui_weak.clone();
                    let pkg_str = pkg_name.to_string();
                    std::thread::spawn(move || {
                        let log_cb = {
                            let ui_weak = ui_weak.clone();
                            move |msg: &str| {
                                let msg_str = msg.to_string();
                                let ui_weak = ui_weak.clone();
                                let _ = slint::invoke_from_event_loop(move || {
                                    if let Some(ui) = ui_weak.upgrade() {
                                        let mut cur_log = ui.get_log_text().to_string();
                                        cur_log += &format!("{}\n", msg_str);
                                        ui.set_log_text(cur_log.into());
                                    }
                                });
                            }
                        };
                        let _ = export_package_files(&img, &pkg_str, &dest_dir, log_cb);
                    });
                }
            }
        });
    }

    {
        let weak = ui_handle.clone();
        main_window.on_add_language_debs(move || {
            if let Some(files) = dialog::FileDialog::new()
                .add_filter("Gói ngôn ngữ .deb", &["deb"])
                .pick_files()
            {
                if let Some(ui) = weak.upgrade() {
                    let mut paths = ui.get_language_deb_paths().to_string();
                    for path in files {
                        if !paths.is_empty() {
                            paths.push('\n');
                        }
                        paths.push_str(&path.to_string_lossy());
                    }
                    ui.set_language_deb_count(paths.lines().count() as i32);
                    ui.set_language_deb_paths(paths.into());
                }
            }
        });
    }

    {
        let weak = ui_handle.clone();
        let image = current_image.clone();
        let selected = selected_languages.clone();
        main_window.on_toggle_language(move |locale, checked| {
            let Some(ui) = weak.upgrade() else {
                return;
            };
            let current = image.lock().unwrap();
            let Some(img) = current.as_ref() else {
                return;
            };
            let code = locale.to_string();
            if img.supported_locales.contains(&code) {
                return;
            }
            let mut choice = selected.lock().unwrap();
            if checked {
                choice.insert(code);
            } else {
                choice.remove(&code);
            }
            update_language_choices(&ui, img, &choice, &ui.get_language_search());
        });
    }
    {
        let weak = ui_handle.clone();
        let image = current_image.clone();
        let selected = selected_languages.clone();
        main_window.on_filter_languages(move |query| {
            if let (Some(ui), Some(img)) = (weak.upgrade(), image.lock().unwrap().as_ref()) {
                update_language_choices(&ui, img, &selected.lock().unwrap(), &query);
            }
        });
    }

    // 11b. Signing Key (RSA-2048 PEM)
    {
        let ui_weak = ui_handle.clone();
        let signing_key = signing_key.clone();
        main_window.on_select_signing_key_clicked(move || {
            if let Some(path) = dialog::FileDialog::new()
                .add_filter("Khóa riêng RSA (.pem)", &["pem"])
                .pick_file()
            {
                let valid = std::fs::read_to_string(&path)
                    .map_err(|e| format!("Không đọc được tệp khóa: {e}"))
                    .and_then(|pem| rsa_sign::RsaPrivateKey::from_pem(&pem).map(|_| ()));
                if let Some(ui) = ui_weak.upgrade() {
                    match valid {
                        Ok(()) => {
                            let label = path
                                .file_name()
                                .map(|n| n.to_string_lossy().to_string())
                                .unwrap_or_else(|| path.display().to_string());
                            *signing_key.lock().unwrap() = Some(path.clone());
                            ui.set_signing_key_text(label.into());
                            ui.set_has_signing_key(true);
                            let mut log = ui.get_log_text().to_string();
                            log += &format!("🔑 Đã chọn khóa ký RSA: {}\n", path.display());
                            ui.set_log_text(log.into());
                            ui.set_status_bar_text("Đã chọn khóa ký RSA cho ISO.".into());
                        }
                        Err(e) => {
                            let mut log = ui.get_log_text().to_string();
                            log += &format!("❌ Khóa RSA không hợp lệ: {e}\n");
                            ui.set_log_text(log.into());
                            ui.set_status_bar_text(format!("Lỗi khóa RSA: {e}").into());
                        }
                    }
                }
            }
        });
    }

    {
        let ui_weak = ui_handle.clone();
        let signing_key = signing_key.clone();
        main_window.on_generate_signing_key_clicked(move || {
            if let Some(dest) = dialog::FileDialog::new()
                .add_filter("Khóa riêng RSA (.pem)", &["pem"])
                .set_file_name("isolite-signing.pem")
                .save_file()
            {
                let res = rsa_sign::generate_rsa_2048_pem().and_then(|priv_pem| {
                    let key = rsa_sign::RsaPrivateKey::from_pem(&priv_pem)?;
                    let pub_pem = key.public_key().to_spki_pem();
                    std::fs::write(&dest, priv_pem.as_bytes()).map_err(|e| e.to_string())?;
                    let pub_path = dest.with_extension("pub.pem");
                    std::fs::write(&pub_path, pub_pem.as_bytes()).map_err(|e| e.to_string())?;
                    Ok(pub_path)
                });
                if let Some(ui) = ui_weak.upgrade() {
                    match res {
                        Ok(pub_path) => {
                            let label = dest
                                .file_name()
                                .map(|n| n.to_string_lossy().to_string())
                                .unwrap_or_else(|| dest.display().to_string());
                            *signing_key.lock().unwrap() = Some(dest.clone());
                            ui.set_signing_key_text(label.into());
                            ui.set_has_signing_key(true);
                            let mut log = ui.get_log_text().to_string();
                            log += &format!(
                                "🔑 Đã tạo cặp khóa RSA-2048 mới:\n  - Khóa riêng: {}\n  - Khóa công khai: {}\n",
                                dest.display(),
                                pub_path.display()
                            );
                            ui.set_log_text(log.into());
                            ui.set_status_bar_text("Đã tạo và chọn khóa ký RSA-2048 mới.".into());
                        }
                        Err(e) => {
                            let mut log = ui.get_log_text().to_string();
                            log += &format!("❌ Không tạo được khóa RSA: {e}\n");
                            ui.set_log_text(log.into());
                            ui.set_status_bar_text(format!("Lỗi tạo khóa: {e}").into());
                        }
                    }
                }
            }
        });
    }

    {
        let ui_weak = ui_handle.clone();
        let signing_key = signing_key.clone();
        main_window.on_clear_signing_key_clicked(move || {
            *signing_key.lock().unwrap() = None;
            if let Some(ui) = ui_weak.upgrade() {
                ui.set_has_signing_key(false);
                ui.set_signing_key_text("Không ký lại (giữ chữ ký gốc)".into());
                ui.set_status_bar_text("Đã bỏ chọn khóa ký RSA.".into());
            }
        });
    }

    // 11c. Branding Folder Repack
    {
        let ui_weak = ui_handle.clone();
        let branding_dir = branding_dir.clone();
        main_window.on_select_branding_clicked(move || {
            if let Some(dir) = dialog::FileDialog::new().pick_folder() {
                let label = dir
                    .file_name()
                    .map(|n| n.to_string_lossy().to_string())
                    .unwrap_or_else(|| dir.display().to_string());
                *branding_dir.lock().unwrap() = Some(dir.clone());
                if let Some(ui) = ui_weak.upgrade() {
                    ui.set_has_branding_dir(true);
                    ui.set_branding_dir_text(label.into());
                    let mut log = ui.get_log_text().to_string();
                    log += &format!("🖼 Đã chọn thư mục ảnh/branding: {}\n", dir.display());
                    ui.set_log_text(log.into());
                    ui.set_status_bar_text("Đã chọn thư mục ảnh để nén vào ISO.".into());
                }
            }
        });
    }

    {
        let ui_weak = ui_handle.clone();
        let branding_dir = branding_dir.clone();
        main_window.on_use_default_branding_clicked(move || {
            let dir = PathBuf::from("branding_edit");
            if dir.is_dir() {
                let abs = std::fs::canonicalize(&dir).unwrap_or(dir);
                *branding_dir.lock().unwrap() = Some(abs.clone());
                if let Some(ui) = ui_weak.upgrade() {
                    ui.set_has_branding_dir(true);
                    ui.set_branding_dir_text("branding_edit".into());
                    let mut log = ui.get_log_text().to_string();
                    log += &format!("🖼 Đã gắn bộ ảnh tiếng Anh tại: {}\n", abs.display());
                    ui.set_log_text(log.into());
                    ui.set_status_bar_text("Sẽ nén bộ ảnh branding_edit vào ISO mới.".into());
                }
            }
        });
    }

    {
        let ui_weak = ui_handle.clone();
        let branding_dir = branding_dir.clone();
        main_window.on_clear_branding_clicked(move || {
            *branding_dir.lock().unwrap() = None;
            if let Some(ui) = ui_weak.upgrade() {
                ui.set_has_branding_dir(false);
                ui.set_branding_dir_text("Không dùng (giữ ảnh gốc)".into());
                ui.set_status_bar_text("Đã bỏ chọn thư mục ảnh branding.".into());
            }
        });
    }

    let collect_plan = move |ui: &MainWindow, img: Image| Plan {
        original_release: img.release.clone(),
        image: Image {
            release: ui.get_iso_release_text().to_string(),
            ..img
        },
        remove: selected_removals.lock().unwrap().clone(),
        debs: staged_debs.lock().unwrap().clone(),
        locales: selected_languages.lock().unwrap().iter().cloned().collect(),
        default_locale: if ui.get_language_index() > 0 {
            ui.get_locale_choices()
                .row_data(ui.get_language_index() as usize)
                .map(|s| s.to_string())
        } else {
            None
        },
        language_debs: ui
            .get_language_deb_paths()
            .lines()
            .filter(|s| !s.is_empty())
            .map(PathBuf::from)
            .collect(),
        clean_flatpak: ui.get_clean_flatpak(),
        remove_updatepool_office: ui.get_remove_updatepool_office(),
        replaced_folders: replaced_folders.lock().unwrap().clone(),
        signing_key: signing_key.lock().unwrap().clone(),
        branding_dir: branding_dir.lock().unwrap().clone(),
    };

    {
        let ui_weak = ui_handle.clone();
        let current_image = current_image.clone();
        let collect_plan = collect_plan.clone();
        main_window.on_save_profile_clicked(move || {
            let (Some(ui), Some(img)) = (ui_weak.upgrade(), current_image.lock().unwrap().clone())
            else {
                return;
            };
            if ui.get_is_loading_iso() || ui.get_is_building() {
                return;
            }
            let Some(destination) = dialog::FileDialog::new()
                .set_title("Lưu cấu hình XML")
                .add_filter("Cấu hình XML", &["xml"])
                .set_file_name("isolite-profile.xml")
                .save_file()
            else {
                return;
            };
            let result = Profile::from_plan(collect_plan(&ui, img)).and_then(|profile| {
                profile.save(&destination)?;
                Ok(profile)
            });
            match result {
                Ok(profile) => {
                    report_profile(
                        &ui,
                        &format!("Đã lưu cấu hình XML: {}", destination.display()),
                    );
                    if destination != profile_path {
                        if let Err(err) = profile.save(&profile_path) {
                            report_profile(
                                &ui,
                                &format!(
                                    "Đã lưu XML tại {}. Không cập nhật được cấu hình tự nạp: {err}",
                                    destination.display()
                                ),
                            );
                        }
                    }
                }
                Err(err) => {
                    let message = format!(
                        "Không lưu được cấu hình XML {}: {err}",
                        destination.display()
                    );
                    report_profile(&ui, &message);
                    dialog::alert_error("Lỗi lưu cấu hình XML", &message);
                }
            }
        });
    }

    // 12. Build ISO Action
    {
        let ui_weak = ui_handle.clone();
        main_window.on_build_iso_clicked(move || {
            let cur = current_image.lock().unwrap().clone();
            if let Some(img) = cur {
                let default_name = ui_weak
                    .upgrade()
                    .map(|ui| suggested_iso_filename(&ui.get_iso_release_text()))
                    .unwrap_or_else(|| suggested_iso_filename(&img.release));
                let dest_opt = dialog::FileDialog::new()
                    .add_filter("Ảnh đĩa ISO", &["iso"])
                    .set_file_name(&default_name)
                    .save_file();

                if let Some(dest_iso) = dest_opt {
                    let ui_weak = ui_weak.clone();

                    if let Some(ui) = ui_weak.upgrade() {
                        ui.set_is_building(true);
                        ui.set_build_progress(0);
                        ui.set_build_status("Đang chuẩn bị gói dữ liệu...".into());
                        ui.set_current_view(4);

                        let plan = collect_plan(&ui, img);

                        std::thread::spawn(move || {
                            let log_cb = {
                                let ui_weak = ui_weak.clone();
                                move |msg: &str| {
                                    let msg_str = msg.to_string();
                                    let ui_weak = ui_weak.clone();
                                    let _ = slint::invoke_from_event_loop(move || {
                                        if let Some(ui) = ui_weak.upgrade() {
                                            let mut cur_log = ui.get_log_text().to_string();
                                            cur_log += &format!("{}\n", msg_str);
                                            ui.set_log_text(cur_log.into());
                                        }
                                    });
                                }
                            };

                            let progress_cb = {
                                let ui_weak = ui_weak.clone();
                                move |pct: i32, msg: &str| {
                                    let msg_str = msg.to_string();
                                    let ui_weak = ui_weak.clone();
                                    let _ = slint::invoke_from_event_loop(move || {
                                        if let Some(ui) = ui_weak.upgrade() {
                                            ui.set_build_progress(pct);
                                            ui.set_build_status(msg_str.into());
                                        }
                                    });
                                }
                            };

                            let res = build_iso(&plan, &dest_iso, log_cb, progress_cb);

                            let _ = slint::invoke_from_event_loop(move || {
                                if let Some(ui) = ui_weak.upgrade() {
                                    ui.set_is_building(false);
                                    match res {
                                        Ok(()) => {
                                            ui.set_build_progress(100);
                                            ui.set_build_status("Hoàn tất tạo ISO!".into());
                                            ui.set_status_bar_text(
                                                "Tạo ảnh ISO tùy chỉnh thành công!".into(),
                                            );
                                        }
                                        Err(e) => {
                                            ui.set_build_status(format!("Lỗi: {}", e).into());
                                            ui.set_status_bar_text(
                                                format!("Đóng gói thất bại: {}", e).into(),
                                            );
                                        }
                                    }
                                }
                            });
                        });
                    }
                }
            }
        });
    }

    // Window controls for custom Slint titlebar
    {
        let ui_weak = main_window.as_weak();
        main_window.on_minimize_window(move || {
            if let Some(ui) = ui_weak.upgrade() {
                ui.window().set_minimized(true);
            }
        });
    }

    {
        let ui_weak = main_window.as_weak();
        main_window.on_maximize_window(move || {
            if let Some(ui) = ui_weak.upgrade() {
                ui.window().set_maximized(!ui.window().is_maximized());
            }
        });
    }

    main_window.on_close_window(|| {
        std::process::exit(0);
    });

    // Center window on screen at startup
    extern "system" {
        fn GetSystemMetrics(nIndex: i32) -> i32;
    }

    main_window.show()?;

    #[cfg(target_os = "windows")]
    {
        win32_icon::apply_taskbar_icon();
        slint::Timer::single_shot(std::time::Duration::from_millis(50), || {
            win32_icon::apply_taskbar_icon();
        });
        slint::Timer::single_shot(std::time::Duration::from_millis(250), || {
            win32_icon::apply_taskbar_icon();
        });
    }

    let scale = main_window.window().scale_factor();
    let win_w = (1260.0 * scale) as i32;
    let win_h = (760.0 * scale) as i32;
    let screen_w = unsafe { GetSystemMetrics(0) }; // SM_CXSCREEN
    let screen_h = unsafe { GetSystemMetrics(1) }; // SM_CYSCREEN
    if screen_w > win_w && screen_h > win_h {
        let pos_x = (screen_w - win_w) / 2;
        let pos_y = (screen_h - win_h) / 2;
        main_window
            .window()
            .set_position(slint::PhysicalPosition::new(pos_x, pos_y));
    }

    slint::run_event_loop()?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::{set_package_removal, suggested_iso_filename, Package, NFS_AI_PACKAGES};

    #[test]
    fn toggling_either_nfs_ai_package_toggles_both() {
        let packages = NFS_AI_PACKAGES.map(|name| Package {
            name: name.into(),
            version: "1".into(),
            protected_package: false,
            installed_kib: None,
            group: String::new(),
        });
        for name in NFS_AI_PACKAGES {
            let mut selected = Default::default();
            set_package_removal(&mut selected, &packages, name, true);
            assert!(NFS_AI_PACKAGES.iter().all(|name| selected.contains(*name)));
            set_package_removal(&mut selected, &packages, name, false);
            assert!(selected.is_empty());
        }
    }

    #[test]
    fn suggested_iso_filename_uses_and_sanitizes_release_name() {
        assert_eq!(
            suggested_iso_filename("NFS Desktop OS V6.0"),
            "NFS Desktop OS V6.0.iso"
        );
        assert_eq!(
            suggested_iso_filename("  custom/os:v1*  "),
            "custom-os-v1-.iso"
        );
        assert_eq!(suggested_iso_filename("   "), "custom-linux.iso");
        assert_eq!(suggested_iso_filename("my-distro.ISO"), "my-distro.ISO");
    }
}
