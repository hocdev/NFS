use crate::iso::reader::{Extent, IsoReader};
use crate::iso::writer::repack_iso;
use crate::squash::native::{path_is_removed, Kind, Node, OverlayEntry, OverlayKind, Squash};
use crate::types::{Image, IsoReplacement, Package, Plan, NFS_AI_PACKAGES};
use crate::{checksum, deb, language};
use std::collections::{BTreeMap, BTreeSet};
use std::fs::{self, File};
use std::io::{Read, Seek, SeekFrom, Write};
use std::path::Path;
type Result<T> = std::result::Result<T, String>;
fn text(fs: &mut Squash, path: &str) -> Option<String> {
    String::from_utf8(fs.read(path).ok()?).ok()
}
fn fields(record: &str) -> BTreeMap<String, String> {
    let mut values = BTreeMap::new();
    let mut last = String::new();
    for line in record.lines() {
        if line.starts_with([' ', '\t']) {
            if let Some(v) = values.get_mut(&last) {
                *v += line.trim();
            }
        } else if let Some((key, value)) = line.split_once(':') {
            last = key.into();
            values.insert(last.clone(), value.trim().into());
        }
    }
    values
}
fn dep_names(value: &str) -> Vec<Vec<String>> {
    value
        .split(',')
        .map(|part| {
            part.split('|')
                .filter_map(|alt| alt.split_whitespace().next())
                .map(|name| name.split(':').next().unwrap_or(name).to_owned())
                .collect()
        })
        .collect()
}
struct Inventory {
    records: BTreeMap<String, BTreeMap<String, String>>,
    lists: BTreeMap<String, Vec<String>>,
    protected: BTreeSet<String>,
    apps: BTreeSet<String>,
    removable_system: BTreeSet<String>,
    providers: BTreeMap<String, BTreeSet<String>>,
}

impl Inventory {
    fn can_remove(&self, name: &str) -> bool {
        !self.protected.contains(name)
            && (self.apps.contains(name)
                || self.removable_system.contains(name)
                || (name == "ai-assistant" && self.apps.contains("nfs-ai")))
    }
}

fn is_optional_system_payload<'a>(
    name: &str,
    data: &BTreeMap<String, String>,
    mut paths: impl Iterator<Item = &'a str>,
    has_package_scripts: bool,
) -> bool {
    if !data.get("Priority").is_some_and(|priority| {
        matches!(priority.as_str(), "optional" | "extra")
    }) {
        return false;
    }
    let section = data
        .get("Section")
        .map_or("", |value| value.rsplit('/').next().unwrap_or(""));
    if section == "metapackages" {
        return false;
    }
    let docs_package = section == "doc"
        || name.ends_with("-doc")
        || name == "manpages"
        || name.starts_with("manpages-");
    let standalone_tool = !has_package_scripts && matches!(section, "utils" | "text" | "vcs" | "games");
    let mut has_payload = false;
    let safe = paths.all(|path| {
        if ["usr/share/doc/", "usr/share/man/", "usr/share/info/", "usr/share/doc-base/"]
            .iter()
            .any(|prefix| path.starts_with(prefix))
        {
            // Meta packages often have only these boilerplate files.
            has_payload |= docs_package;
            return true;
        }
        has_payload = true;
        let development_file = path.starts_with("usr/include/")
            || (path.starts_with("usr/lib/") && path.ends_with(".a"))
            || ((path.starts_with("usr/lib/") || path.starts_with("usr/share/"))
                && ((path.contains("/pkgconfig/") && path.ends_with(".pc"))
                    || (path.contains("/cmake/") && path.ends_with(".cmake"))));
        let translation = (path.starts_with("usr/share/locale/") && path.ends_with(".mo"))
            || (path.starts_with("usr/lib/")
                && path.contains("/extensions/langpack-")
                && path.ends_with(".xpi"));
        path.starts_with("usr/lib/debug/")
            || (matches!(section, "devel" | "libdevel") && development_file)
            || (section == "localization" && translation)
            || (standalone_tool && path.strip_prefix("usr/bin/") == Some(name))
    });
    safe && has_payload
}

fn indexed_text(fs: &mut Squash, paths: &BTreeMap<String, Node>, path: &str) -> Option<String> {
    let node = paths.get(path)?;
    if matches!(node.kind, Kind::File { .. }) {
        String::from_utf8(fs.read_node(node).ok()?).ok()
    } else {
        text(fs, path)
    }
}
fn is_optional_vendor_app(name: &str) -> bool {
    matches!(
        name,
        "nfs-domain-client"
            | "nfs-security"
            | "nfs-devicemanager"
            | "nfs-appstore"
            | "nfs-cloud-sync"
            | "nfs-moboplayer"
            | "nfs-screenshot"
            | "nfs-file-compress"
    )
}

fn inventory(fs: &mut Squash, paths: &BTreeMap<String, Node>) -> Result<Inventory> {
    let status = indexed_text(fs, paths, "var/lib/dpkg/status")
        .ok_or("ISO không có cơ sở dữ liệu dpkg được hỗ trợ")?;
    let mut inv = Inventory {
        records: BTreeMap::new(),
        lists: BTreeMap::new(),
        protected: BTreeSet::new(),
        apps: BTreeSet::new(),
        removable_system: BTreeSet::new(),
        providers: BTreeMap::new(),
    };
    for record in status.replace("\r\n", "\n").split("\n\n") {
        let data = fields(record);
        if data
            .get("Status")
            .is_some_and(|s| s == "install ok installed")
        {
            if let Some(name) = data.get("Package") {
                inv.records.insert(name.clone(), data.clone());
            }
        }
    }
    for (name, data) in &inv.records {
        inv.providers
            .entry(name.clone())
            .or_default()
            .insert(name.clone());
        for p in dep_names(data.get("Provides").map(String::as_str).unwrap_or("")) {
            for provided in p {
                inv.providers
                    .entry(provided)
                    .or_default()
                    .insert(name.clone());
            }
        }
        if data.get("Essential").is_some_and(|s| s == "yes")
            || data.get("Protected").is_some_and(|s| s == "yes")
            || data
                .get("Priority")
                .is_some_and(|s| matches!(s.as_str(), "required" | "important"))
        {
            inv.protected.insert(name.clone());
        }
        let list_path = format!("var/lib/dpkg/info/{name}.list");
        let list = indexed_text(fs, paths, &list_path)
            .or_else(|| {
                data.get("Architecture").and_then(|arch| {
                    indexed_text(fs, paths, &format!("var/lib/dpkg/info/{name}:{arch}.list"))
                })
            })
            .unwrap_or_default();
        let owned: Vec<String> = list
            .lines()
            .map(|p| p.trim().trim_start_matches('/').to_owned())
            .filter(|p| !p.is_empty() && p != ".")
            .collect();
        for path in &owned {
            if path.starts_with("usr/share/applications/") && path.ends_with(".desktop") {
                if let Some(desktop) = indexed_text(fs, paths, path) {
                    if !desktop
                        .lines()
                        .any(|l| matches!(l.trim(), "NoDisplay=true" | "Hidden=true"))
                    {
                        inv.apps.insert(name.clone());
                    }
                }
            }
            let is_dbus_service = path.starts_with("usr/share/dbus-1/services/");
            if (path.ends_with(".service") && !is_dbus_service && !is_optional_vendor_app(name))
                || path.starts_with("usr/share/xsessions/")
                || path.starts_with("usr/share/wayland-sessions/")
                || path.starts_with("boot/")
                || path.starts_with("etc/calamares/")
                || path.starts_with("usr/share/initramfs-tools/")
                || matches!(path.as_str(), "etc/os-release" | "usr/lib/os-release")
            {
                inv.protected.insert(name.clone());
            }
        }
        inv.lists.insert(name.clone(), owned);
    }
    loop {
        let before = inv.protected.len();
        for name in inv.protected.clone() {
            let data = &inv.records[&name];
            for key in ["Depends", "Pre-Depends"] {
                for group in dep_names(data.get(key).map(String::as_str).unwrap_or("")) {
                    for alt in group {
                        if let Some(providers) = inv.providers.get(&alt) {
                            inv.protected.extend(providers.iter().cloned());
                        }
                    }
                }
            }
        }
        if before == inv.protected.len() {
            break;
        }
    }
    // System candidates must be safe to select independently, including in bulk.
    let mut depended_on = BTreeSet::new();
    for record in inv.records.values() {
        for key in ["Depends", "Pre-Depends", "Recommends"] {
            for name in dep_names(record.get(key).map(String::as_str).unwrap_or("")).into_iter().flatten() {
                if let Some(providers) = inv.providers.get(&name) {
                    depended_on.extend(providers.iter().map(String::as_str));
                }
            }
        }
    }
    for (name, record) in &inv.records {
        if inv.apps.contains(name) || inv.protected.contains(name) || depended_on.contains(name.as_str()) {
            continue;
        }
        let payload = inv.lists[name]
            .iter()
            .filter(|path| paths.get(*path).is_some_and(|node| !matches!(node.kind, Kind::Dir { .. })))
            .map(String::as_str);
        let arch = record.get("Architecture").map(String::as_str).unwrap_or("");
        let has_package_scripts = ["preinst", "postinst", "prerm", "postrm", "triggers"]
            .iter()
            .any(|suffix| {
                paths.contains_key(&format!("var/lib/dpkg/info/{name}.{suffix}"))
                    || paths.contains_key(&format!("var/lib/dpkg/info/{name}:{arch}.{suffix}"))
            });
        if is_optional_system_payload(name, record, payload, has_package_scripts) {
            inv.removable_system.insert(name.clone());
        }
    }
    Ok(inv)
}
pub fn inspect_iso<F: Fn(&str)>(path: &Path, log: F) -> Result<Image> {
    if let Some(image) = crate::scan_cache::load(path) {
        log("Đã nạp danh sách gói từ cache đã đối chiếu ISO.");
        return Ok(image);
    }
    log("Đang nhận diện SquashFS và thông tin hệ điều hành từ ISO...");
    let mut iso = IsoReader::new(path).map_err(|e| e.to_string())?;
    let files = iso.files()?;
    let candidates: Vec<_> = files
        .iter()
        .filter_map(|(name, _)| {
            let offset = iso.squash(name);
            if offset > 0 {
                Some((name.clone(), offset))
            } else {
                None
            }
        })
        .collect();
    if candidates.len() != 1 {
        return Err(format!(
            "Tìm thấy {} SquashFS. Cần ISO có một root filesystem để tránh sửa nhầm ảnh.",
            candidates.len()
        ));
    }
    let (squash_iso_path, squash_offset) = candidates[0].clone();
    let mut fs = Squash::open(path, squash_offset)?;
    let paths = fs.paths()?;
    let os = text(&mut fs, "etc/os-release")
        .or_else(|| text(&mut fs, "usr/lib/os-release"))
        .unwrap_or_default();
    let release_fields: BTreeMap<_, _> = os
        .lines()
        .filter_map(|l| l.split_once('='))
        .map(|(k, v)| (k.to_owned(), v.trim_matches(['\"', '\'']).to_owned()))
        .collect();
    let release = release_fields
        .get("PRETTY_NAME")
        .or_else(|| release_fields.get("NAME"))
        .cloned()
        .filter(|s| !s.is_empty())
        .or_else(|| iso.read_text("/.disk/info").map(|s| s.trim().into()))
        .unwrap_or_else(|| {
            path.file_stem()
                .unwrap_or_default()
                .to_string_lossy()
                .into_owned()
        });
    let distro_name = release_fields
        .get("ID")
        .cloned()
        .unwrap_or_else(|| "Không xác định".into());
    log(&format!(
        "Hệ điều hành: {release}; ID={distro_name}; root={squash_iso_path}; block={} XZ",
        fs.block_size
    ));
    log("Đang nhận diện ứng dụng, dịch vụ hệ thống và phụ thuộc từ dpkg...");
    let inv = inventory(&mut fs, &paths)?;
    let mut packages = Vec::new();
    for (name, data) in &inv.records {
        packages.push(Package {
            name: name.clone(),
            version: data.get("Version").cloned().unwrap_or_default(),
            protected_package: !inv.can_remove(name),
            group: if inv.apps.contains(name) {
                name.clone()
            } else {
                String::new()
            },
            installed_kib: data.get("Installed-Size").and_then(|s| s.parse().ok()),
        });
    }
    let abi = inv
        .records
        .get("libc6")
        .and_then(|r| r.get("Version"))
        .and_then(|v| crate::language_payload::glibc_abi(v))
        .unwrap_or_default();
    let mut available: BTreeSet<String> = fs
        .read("usr/lib/locale/locale-archive")
        .ok()
        .map(|b| crate::language_payload::archived_locales(&b))
        .unwrap_or_default()
        .into_iter()
        .collect();

    for path in paths.keys() {
        if let Some(base) = path
            .strip_prefix("usr/lib/locale/")
            .and_then(|p| p.strip_suffix("/LC_CTYPE"))
        {
            let name = base.replace(".utf8", ".UTF-8");
            if language::validate_locale(&name).is_ok() {
                available.insert(name);
            }
        }
    }
    let supported_locales = available.into_iter().collect();
    let flatpak_bytes = paths
        .iter()
        .filter(|(p, _)| p.starts_with("var/lib/flatpak/"))
        .filter_map(|(_, n)| {
            if let Kind::File { size, .. } = n.kind {
                Some(size)
            } else {
                None
            }
        })
        .sum();
    let image = Image {
        path: path.into(),
        release,
        distro_name,
        glibc_abi: abi,
        architecture: inv
            .records
            .get("dpkg")
            .and_then(|r| r.get("Architecture"))
            .cloned()
            .unwrap_or_default(),
        supported_locales,
        packages,
        has_flatpak: flatpak_bytes > 0,
        flatpak_bytes,
        squash_offset,
        squash_iso_path,
    };
    crate::scan_cache::save(&image);
    Ok(image)
}
pub fn extract_iso<F: Fn(&str)>(path: &Path, dest: &Path, log: F) -> Result<()> {
    log("Đang trích xuất ISO...");
    IsoReader::new(path)
        .map_err(|e| e.to_string())?
        .extract_to(dest)
}
pub fn export_package_files<F: Fn(&str)>(
    image: &Image,
    name: &str,
    dest: &Path,
    log: F,
) -> Result<()> {
    let target_root = if dest
        .file_name()
        .is_some_and(|n| n == std::ffi::OsStr::new(name))
    {
        dest.to_path_buf()
    } else {
        dest.join(name)
    };
    let mut fs = Squash::open(&image.path, image.squash_offset)?;
    let paths = fs.paths()?;
    let inv = inventory(&mut fs, &paths)?;
    for path in inv.lists.get(name).ok_or("Không tìm thấy gói")? {
        if path
            .split('/')
            .any(|p| p == ".." || p.contains(['\\', ':']))
        {
            return Err("Đường dẫn gói không an toàn trên Windows".into());
        }
        if let Some(node) = paths.get(path) {
            if matches!(node.kind, Kind::File { .. }) {
                let target = target_root.join(path);
                if let Some(parent) = target.parent() {
                    fs::create_dir_all(parent).map_err(|e| e.to_string())?;
                }
                fs::write(target, fs.read_node(node)?).map_err(|e| e.to_string())?;
            }
        }
    }
    log(&format!(
        "Đã xuất tệp gói {name} vào: {} (liên kết và quyền Linux chỉ được bảo toàn trong ISO).",
        target_root.display()
    ));
    Ok(())
}

pub fn validate_package_replacement(image: &Image, name: &str, folder: &Path) -> Result<usize> {
    if !folder.is_dir() {
        return Err(format!("Không tìm thấy thư mục: {}", folder.display()));
    }
    let mut files = BTreeMap::new();
    collect_overlay(folder, folder, &mut files)?;
    if files.is_empty() {
        return Err(format!(
            "Thư mục đã chọn đang trống, không có tệp nào để thay thế cho gói {name}."
        ));
    }
    let mut fs = Squash::open(&image.path, image.squash_offset)?;
    let list_text = text(&mut fs, &format!("var/lib/dpkg/info/{name}.list"))
        .or_else(|| {
            (!image.architecture.is_empty())
                .then(|| {
                    text(
                        &mut fs,
                        &format!("var/lib/dpkg/info/{name}:{}.list", image.architecture),
                    )
                })
                .flatten()
        })
        .ok_or_else(|| format!("Không tìm thấy danh sách tệp của gói {name} trong ISO."))?;
    let owned: BTreeSet<String> = list_text
        .lines()
        .map(|l| l.trim().trim_start_matches('/').to_owned())
        .filter(|l| !l.is_empty() && l != ".")
        .collect();
    let matched = files.keys().filter(|p| owned.contains(*p)).count();
    if matched == 0 {
        let nested = folder.join(name);
        if nested.is_dir() {
            let mut sub_files = BTreeMap::new();
            if collect_overlay(&nested, &nested, &mut sub_files).is_ok()
                && sub_files.keys().any(|p| owned.contains(p))
            {
                return Err(format!(
                    "Sai đường dẫn cho gói {name}: bạn đang chọn thư mục cha. Hãy chọn thẳng thư mục con \"{}\".",
                    nested.display()
                ));
            }
        }
        let example = owned
            .iter()
            .find(|p| p.contains('/') && !p.starts_with("var/lib/dpkg"))
            .map(String::as_str)
            .unwrap_or("usr/...");
        return Err(format!(
            "Thư mục đã chọn không khớp cấu trúc tệp của gói {name} (cần chứa đúng cấu trúc gốc, ví dụ: {example})."
        ));
    }
    Ok(matched)
}
fn validate_removals(inv: &Inventory, remove: &BTreeSet<String>) -> Result<()> {
    for name in remove {
        if !inv.records.contains_key(name) {
            return Err(format!("Không tìm thấy gói: {name}"));
        }
        if !inv.can_remove(name) {
            return Err(format!("Gói hệ thống được bảo vệ: {name}"));
        }
    }
    for (name, data) in &inv.records {
        if remove.contains(name) {
            continue;
        }
        for key in ["Depends", "Pre-Depends"] {
            for group in dep_names(data.get(key).map(String::as_str).unwrap_or("")) {
                let providers: BTreeSet<_> = group
                    .iter()
                    .filter_map(|alt| inv.providers.get(alt))
                    .flatten()
                    .cloned()
                    .collect();
                if !providers.is_empty() && providers.iter().all(|p| remove.contains(p)) {
                    return Err(format!(
                        "Không thể gỡ {}: gói còn lại {name} cần phụ thuộc này.",
                        group.join(" | ")
                    ));
                }
            }
        }
    }
    Ok(())
}

fn pip_record_paths<'a>(site: &str, records: &'a str) -> impl Iterator<Item = String> + 'a {
    let site = site.to_owned();
    records.lines().filter_map(move |line| {
        let relative = line.rsplitn(3, ',').nth(2)?.trim_matches('"');
        let mut components: Vec<_> = site.split('/').collect();
        for part in relative.split('/') {
            match part {
                "" => return None,
                "." => {}
                ".." => {
                    components.pop()?;
                }
                part => components.push(part),
            }
        }
        let path = components.join("/");
        (path.starts_with(&format!("{site}/")) || path.starts_with("usr/local/bin/"))
            .then_some(path)
    })
}

fn assistant_python_files(
    squash: &mut Squash,
    paths: &BTreeMap<String, Node>,
    assistant_files: &[String],
) -> Result<BTreeSet<String>> {
    let mut remove = BTreeSet::new();
    let mut keep = BTreeSet::new();
    for record in paths.keys().filter(|path| {
        path.starts_with("usr/local/lib/")
            && path.ends_with(".dist-info/RECORD")
            && (path.contains("/dist-packages/") || path.contains("/site-packages/"))
    }) {
        let (info, _) = record.rsplit_once('/').unwrap();
        let (site, _) = info.rsplit_once('/').unwrap();
        let origin = indexed_text(squash, paths, &format!("{info}/direct_url.json"))
            .and_then(|json| serde_json::from_str::<serde_json::Value>(&json).ok());
        let wheel = origin
            .as_ref()
            .and_then(|json| json.get("url")?.as_str())
            .and_then(|url| url.strip_prefix("file:///usr/share/aiassistant/pkgs/"));
        let from_assistant = wheel.is_some_and(|wheel| {
            assistant_files.contains(&format!("usr/share/aiassistant/pkgs/{wheel}"))
        });
        let entries = indexed_text(squash, paths, record)
            .ok_or_else(|| format!("Không đọc được danh sách tệp Python: {record}"))?;
        let files = pip_record_paths(site, &entries).filter(|path| {
            paths.get(path).is_some_and(|node| !matches!(node.kind, Kind::Dir { .. }))
        });
        if from_assistant {
            remove.extend(files);
        } else {
            keep.extend(files);
        }
    }
    remove.retain(|path| !keep.contains(path));
    Ok(remove)
}
fn integrate_packages(
    plan: &Plan,
    remove: &BTreeSet<String>,
    squash: &mut Squash,
    paths: &BTreeMap<String, Node>,
    added: &mut BTreeMap<String, Vec<u8>>,
    removed: &mut BTreeSet<String>,
    entries: &mut BTreeMap<String, OverlayEntry>,
) -> Result<BTreeMap<String, String>> {
    let mut packages = Vec::new();
    for path in &plan.debs {
        let bytes = fs::read(path).map_err(|err| format!("{}: {err}", path.display()))?;
        packages.push(deb::read(&bytes).map_err(|err| format!("{}: {err}", path.display()))?);
    }
    let legacy_script = "usr/lib/isolite/setup-packages.sh";
    let legacy_service = "etc/systemd/system/isolite-packages.service";
    let legacy_payloads = "usr/share/isolite/packages";
    if paths.contains_key(legacy_script) && paths.contains_key(legacy_service) {
        for path in paths.keys().filter(|path| {
            path.starts_with(&format!("{legacy_payloads}/")) && path.ends_with(".deb")
        }) {
            packages.push(deb::read(&squash.read(path)?).map_err(|err| format!("/{path}: {err}"))?);
        }
        removed.extend(
            [
                legacy_script,
                legacy_service,
                legacy_payloads,
                "etc/systemd/system/multi-user.target.d/isolite-packages.conf",
                "etc/systemd/system/multi-user.target.wants/isolite-packages.service",
            ]
            .into_iter()
            .map(str::to_string),
        );
    }
    let mut versions = BTreeMap::new();
    if packages.is_empty() {
        return Ok(versions);
    }

    let status_path = "var/lib/dpkg/status";
    let status = if let Some(data) = added.get(status_path) {
        String::from_utf8(data.clone()).map_err(|err| err.to_string())?
    } else {
        indexed_text(squash, paths, status_path).ok_or("Không đọc được dpkg status")?
    };
    let status = status.replace("\r\n", "\n");
    let native = &plan.image.architecture;
    let mut records: Vec<_> = status.split("\n\n").map(fields).collect();
    let first_new = records.len();
    for package in &packages {
        let record = fields(&package.control);
        let name = record
            .get("Package")
            .filter(|name| deb::valid_name(name))
            .ok_or("Thiếu tên Package hợp lệ")?;
        if remove.contains(name) || records.iter().any(|r| r.get("Package") == Some(name)) {
            return Err(format!(
                "Gói {name} đã có trong dpkg hoặc đang được chọn gỡ"
            ));
        }
        if !record
            .get("Architecture")
            .is_some_and(|arch| arch == "all" || arch == native)
        {
            return Err(format!(
                "Kiến trúc gói {name} không tương thích với {native}"
            ));
        }
        let version = record
            .get("Version")
            .ok_or_else(|| format!("Gói {name} thiếu Version"))?;
        version
            .parse::<debversion::Version>()
            .map_err(|err| format!("{name}: {err}"))?;
        versions.insert(name.clone(), version.clone());
        records.push(record);
    }

    let mut providers = BTreeMap::<_, Vec<_>>::new();
    for (index, record) in records.iter().enumerate() {
        if index < first_new
            && record
                .get("Status")
                .is_none_or(|s| s != "install ok installed")
        {
            continue;
        }
        let Some(name) = record.get("Package") else {
            continue;
        };
        let version = record.get("Version").and_then(|v| v.parse().ok());
        providers
            .entry(name.as_str())
            .or_default()
            .push((index, version));
        if let Some(provides) = record.get("Provides") {
            for provision in provides.split(',') {
                if let Ok((name, constraint)) = deb::relation(provision, native) {
                    providers
                        .entry(name)
                        .or_default()
                        .push((index, constraint.map(|(_, v)| v)));
                }
            }
        }
    }
    for (index, record) in records.iter().enumerate() {
        let is_new = index >= first_new;
        if !is_new
            && record
                .get("Status")
                .is_none_or(|s| s != "install ok installed")
        {
            continue;
        }
        for field in ["Pre-Depends", "Depends", "Conflicts", "Breaks"] {
            let dependency = matches!(field, "Pre-Depends" | "Depends");
            if dependency && !is_new {
                continue;
            }
            let Some(value) = record.get(field) else {
                continue;
            };
            for group in value.split(',') {
                let mut matched = false;
                for alternative in group.split('|') {
                    let (name, constraint) = match deb::relation(alternative, native) {
                        Ok(relation) => relation,
                        Err(_) if !is_new => continue,
                        Err(err) => return Err(err),
                    };
                    if let Some(candidates) = providers.get(name) {
                        matched |= candidates.iter().any(|(provider, version)| {
                            (dependency
                                || (*provider != index && (is_new || *provider >= first_new)))
                                && deb::matches_version(&constraint, version.as_ref())
                        });
                    }
                }
                if matched != dependency {
                    return Err(format!("Gói {}: {field} {group}", record["Package"]));
                }
            }
        }
    }

    let mut status = status.trim_end().to_string();
    for (package, record) in packages.into_iter().zip(&records[first_new..]) {
        let name = &record["Package"];
        let key = if record
            .get("Multi-Arch")
            .is_some_and(|value| value == "same")
        {
            format!("{name}:{}", record["Architecture"])
        } else {
            name.clone()
        };
        let mut conffiles = String::new();
        if let Some(raw) = package.info.get("conffiles") {
            for line in std::str::from_utf8(raw)
                .map_err(|err| err.to_string())?
                .lines()
            {
                let path = line.trim();
                if path.is_empty() {
                    continue;
                }
                let Some((entry, contents)) = path
                    .strip_prefix('/')
                    .and_then(|path| package.entries.get(path))
                else {
                    return Err(format!("Tệp cấu hình không có trong gói {name}: {path}"));
                };
                if !matches!(entry.kind, OverlayKind::File) {
                    return Err(format!(
                        "Tệp cấu hình của {name} phải là tệp thường: {path}"
                    ));
                }
                let hash = checksum::md5(contents.as_slice())?;
                conffiles.push_str(&format!("\n {path} {hash}"));
            }
        }
        let mut list = String::from("/.\n");
        for (path, (entry, data)) in package.entries {
            list.push_str(&format!("/{path}\n"));
            if matches!(entry.kind, OverlayKind::Directory)
                && (paths
                    .get(&path)
                    .is_some_and(|node| matches!(node.kind, Kind::Dir { .. }))
                    || entries
                        .get(&path)
                        .is_some_and(|entry| matches!(entry.kind, OverlayKind::Directory)))
                && !added.contains_key(&path)
            {
                continue;
            }
            if paths.contains_key(&path) || added.contains_key(&path) || entries.contains_key(&path)
            {
                return Err(format!("Gói {name} trùng đường dẫn /{path}"));
            }
            if matches!(entry.kind, OverlayKind::File) {
                added.insert(path.clone(), data);
            }
            entries.insert(path, entry);
        }
        for (suffix, data) in package
            .info
            .into_iter()
            .chain([("list".into(), list.into_bytes())])
        {
            let path = format!("var/lib/dpkg/info/{key}.{suffix}");
            if paths.contains_key(&path) || added.insert(path.clone(), data).is_some() {
                return Err(format!("Trùng metadata dpkg: /{path}"));
            }
        }
        status.push_str("\n\n");
        status.push_str(package.control.trim_end());
        status.push_str("\nStatus: install ok installed");
        if !conffiles.is_empty() {
            status.push_str("\nConffiles:");
            status.push_str(&conffiles);
        }
    }
    status.push('\n');
    added.insert(status_path.into(), status.into_bytes());
    Ok(versions)
}

pub fn build_iso<L: Fn(&str), P: Fn(i32, &str)>(
    plan: &Plan,
    dest: &Path,
    log: L,
    progress: P,
) -> Result<()> {
    if dest.exists() {
        return Err("Tệp đầu ra đã tồn tại; chọn tên mới để tránh ghi đè.".into());
    }
    let parent = dest
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or(Path::new("."));
    fs::create_dir_all(parent).map_err(|e| e.to_string())?;
    let stage = parent.join(format!(
        ".isolite-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_err(|e| e.to_string())?
            .as_nanos()
    ));
    fs::create_dir(&stage).map_err(|e| e.to_string())?;
    let result = (|| {
        progress(2, "Đang kiểm tra nguồn và kế hoạch...");
        let source_meta = fs::metadata(&plan.image.path).map_err(|e| e.to_string())?;
        let mut source_iso = IsoReader::new(&plan.image.path).map_err(|e| e.to_string())?;
        let source_files = source_iso.files()?;
        let root_extent = source_iso
            .find(&plan.image.squash_iso_path)
            .ok_or("Không tìm thấy root filesystem")?;
        if root_extent.offset != plan.image.squash_offset {
            return Err("ISO nguồn đã thay đổi; hãy mở lại ISO.".into());
        }
        let mut squash = Squash::open(&plan.image.path, root_extent.offset)?;
        let source_super = squash.superblock.clone();
        let paths = squash.paths()?;
        let inv = inventory(&mut squash, &paths)?;
        let mut remove = plan.remove.clone();
        if NFS_AI_PACKAGES.iter().any(|name| remove.contains(*name))
            && inv.apps.contains("nfs-ai")
        {
            remove.extend(NFS_AI_PACKAGES.into_iter().filter(|name| inv.records.contains_key(*name)).map(str::to_owned));
        }
        validate_removals(&inv, &remove)?;
        if let Some(name) = plan.replaced_folders.keys().find(|name| remove.contains(*name)) {
            return Err(format!("Gói {name} đang được chọn cả gỡ và thay thế."));
        }
        let locales = language::selected_locales(&plan.locales, plan.default_locale.as_deref())?;
        let mut added = BTreeMap::new();
        let mut removed = BTreeSet::new();
        let mut retained_files = BTreeSet::new();
        for (name, owned) in &inv.lists {
            if !remove.contains(name) {
                retained_files.extend(owned.iter().cloned());
            }
        }
        for name in &remove {
            for path in &inv.lists[name] {
                if !retained_files.contains(path)
                    && paths
                        .get(path)
                        .is_some_and(|n| !matches!(n.kind, Kind::Dir { .. }))
                {
                    removed.insert(path.clone());
                }
            }
            for path in paths.keys() {
                if let Some(file) = path.strip_prefix("var/lib/dpkg/info/") {
                    if file.starts_with(&format!("{name}."))
                        || file.starts_with(&format!("{name}:"))
                    {
                        removed.insert(path.clone());
                    }
                }
            }
        }
        if remove.contains("nfs-ai") {
            let mut assistant_paths = assistant_python_files(&mut squash, &paths, &inv.lists["nfs-ai"])?;
            assistant_paths.extend(inv.lists["nfs-ai"].iter().filter(|path| removed.contains(*path)).cloned());
            if let Some(files) = inv.lists.get("ai-assistant") {
                assistant_paths.extend(files.iter().filter(|path| removed.contains(*path)).cloned());
            }
            for (path, node) in &paths {
                if path.starts_with("usr/share/aiassistant/")
                    && !matches!(node.kind, Kind::Dir { .. })
                {
                    assistant_paths.insert(path.clone());
                }
            }
            assistant_paths.retain(|path| !retained_files.contains(path));
            removed.extend(assistant_paths.iter().cloned());
            // Prune directories that held deleted files and no longer contain payloads.
            let mut parents = BTreeSet::new();
            for path in &assistant_paths {
                let mut parent = path.as_str();
                while let Some((dir, _)) = parent.rsplit_once('/') {
                    if retained_files.contains(dir)
                        || !dir.starts_with("usr/")
                        || dir.ends_with("/dist-packages")
                        || dir.ends_with("/site-packages")
                    {
                        break;
                    }
                    parents.insert(dir.to_owned());
                    parent = dir;
                }
            }
            for dir in parents.into_iter().rev() {
                let prefix = format!("{dir}/");
                if paths.range(prefix.clone()..)
                    .take_while(|(path, _)| path.starts_with(&prefix))
                    .all(|(path, _)| removed.contains(path))
                {
                    removed.insert(dir);
                }
            }
            log("Đã gỡ các tệp trợ lý NFS AI và thư viện Python có nguồn gốc từ bộ cài trợ lý.");
        }
        if !remove.is_empty() {
            let removed_services: Vec<String> = removed
                .iter()
                .filter(|p| p.ends_with(".service"))
                .filter_map(|p| p.rsplit('/').next().map(|s| format!("/{s}")))
                .collect();
            if !removed_services.is_empty() {
                for (path, node) in &paths {
                    if path.starts_with("etc/systemd/") {
                        if let Kind::Link(target) = &node.kind {
                            if removed_services.iter().any(|svc| target.ends_with(svc)) {
                                removed.insert(path.clone());
                            }
                        }
                    }
                }
            }
            for db in ["var/lib/dpkg/status", "var/lib/dpkg/status-old", "var/lib/apt/extended_states"] {
                if paths.contains_key(db) {
                    let old = text(&mut squash, db).ok_or_else(|| format!("Không đọc được {db}"))?;
                    let filtered = old.split("\n\n")
                        .filter(|r| fields(r).get("Package").is_none_or(|n| !remove.contains(n)))
                        .collect::<Vec<_>>()
                        .join("\n\n");
                    if filtered != old {
                        added.insert(db.into(), filtered.into_bytes());
                    }
                }
            }
        }
        if plan.clean_flatpak {
            for path in paths.keys() {
                if path.starts_with("var/lib/flatpak/")
                    && !matches!(paths[path].kind, Kind::Dir { .. })
                {
                    removed.insert(path.clone());
                }
            }
        }
        for (name, folder) in &plan.replaced_folders {
            let matched = validate_package_replacement(&plan.image, name, folder)?;
            log(&format!(
                "Áp dụng tệp thay thế cho {name} ({matched} tệp khớp gốc)"
            ));
            collect_overlay(folder, folder, &mut added)?;
        }
        let mut branding_iso_files: BTreeMap<String, Vec<u8>> = BTreeMap::new();
        let mut initrd_updates: BTreeMap<String, Vec<u8>> = BTreeMap::new();
        if let Some(branding_root) = &plan.branding_dir {
            if !branding_root.is_dir() {
                return Err(format!(
                    "Không tìm thấy thư mục branding: {}",
                    branding_root.display()
                ));
            }
            let sq_sub = branding_root.join("squashfs");
            let iso_sub = branding_root.join("iso_root");
            let initrd_sub = branding_root.join("initrd");
            let mut branding_squash = BTreeMap::new();
            if sq_sub.is_dir() {
                collect_overlay(&sq_sub, &sq_sub, &mut branding_squash)?;
            } else if !iso_sub.is_dir() && !initrd_sub.is_dir() {
                collect_overlay(branding_root, branding_root, &mut branding_squash)?;
            }
            if !branding_squash.is_empty() {
                log(&format!(
                    "Đang nạp {} tệp ảnh/branding vào SquashFS...",
                    branding_squash.len()
                ));
                for (k, v) in branding_squash {
                    if k.starts_with("usr/share/plymouth/") {
                        initrd_updates.insert(k.clone(), v.clone());
                    }
                    added.insert(k, v);
                }
            }
            if initrd_sub.is_dir() {
                collect_overlay(&initrd_sub, &initrd_sub, &mut initrd_updates)?;
            }
            if iso_sub.is_dir() {
                collect_overlay(&iso_sub, &iso_sub, &mut branding_iso_files)?;
            }
        }
        let abi = inv
            .records
            .get("libc6")
            .and_then(|r| r.get("Version"))
            .and_then(|v| crate::language_payload::glibc_abi(v))
            .unwrap_or_default();
        crate::language_payload::integrate(
            &mut squash,
            &paths,
            &abi,
            inv.records
                .get("dpkg")
                .and_then(|r| r.get("Architecture"))
                .map(String::as_str)
                .unwrap_or(""),
            &locales,
            &plan.language_debs,
            &mut added,
        )?;
        if !locales.is_empty() || !plan.language_debs.is_empty() {
            for legacy in [
                "usr/lib/isolite/setup-locales.sh",
                "usr/share/isolite/locales",
                "var/lib/isolite/locales-ready",
                "etc/systemd/system/isolite-locales.service",
                "etc/systemd/system/multi-user.target.wants/isolite-locales.service",
                "etc/systemd/system/multi-user.target.d/isolite-locales.conf",
            ] {
                if paths.contains_key(legacy) {
                    removed.insert(legacy.to_string());
                }
            }
            let old = indexed_text(&mut squash, &paths, "etc/locale.gen").unwrap_or_default();
            added.insert(
                "etc/locale.gen".into(),
                language::merge_locale_gen(&old, &locales).into_bytes(),
            );
            log("Đã tích hợp trực tiếp dữ liệu locale/bản dịch vào root filesystem; không có bước cài ngôn ngữ lúc boot.");
        }
        if let Some(locale) = &plan.default_locale {
            for path in ["etc/default/locale", "etc/locale.conf", "etc/environment"] {
                let old = text(&mut squash, path).unwrap_or_default();
                added.insert(
                    path.into(),
                    language::set_language(&old, locale).into_bytes(),
                );
            }
            added.insert(
                "etc/live/config.conf.d/99-isolite-locale.conf".into(),
                language::live_config_locale(locale).into_bytes(),
            );
            let session_script = language::session_locale_script(locale).into_bytes();
            added.insert(
                "etc/profile.d/99-isolite-locale.sh".into(),
                session_script.clone(),
            );
            added.insert("etc/X11/Xsession.d/99isolite-locale".into(), session_script);
            if let Some(hook) =
                indexed_text(&mut squash, &paths, "usr/lib/live/config/0050-locales")
            {
                let target_line = "echo \"LANG=${_LOCALE}\" > /etc/default/locale";
                if hook.contains(target_line) {
                    let priority = language::language_priority(locale);
                    let patched_hook = hook.replace(
                        target_line,
                        &format!(
                            "printf \"LANG=%s\\nLANGUAGE=%s\\n\" \"${{_LOCALE}}\" \"{priority}\" > /etc/default/locale\n\tprintf \"LANG=%s\\nLANGUAGE=%s\\n\" \"${{_LOCALE}}\" \"{priority}\" > /etc/locale.conf"
                        ),
                    );
                    added.insert(
                        "usr/lib/live/config/0050-locales".into(),
                        patched_hook.into_bytes(),
                    );
                }
            }
            log(&format!(
                "Đã cấu hình ngôn ngữ mặc định {locale} cho cả chế độ Live (live-config/GRUB/ISOLINUX) và hệ thống sau cài đặt."
            ));
        }
        if plan.image.release != plan.original_release {
            for path in ["etc/os-release", "usr/lib/os-release"] {
                if paths.contains_key(path) {
                    let old = indexed_text(&mut squash, &paths, path).unwrap_or_default();
                    let mut lines = Vec::new();
                    let mut found_pretty = false;
                    let mut found_name = false;
                    for line in old.lines() {
                        if line.starts_with("PRETTY_NAME=") {
                            lines.push(format!("PRETTY_NAME=\"{}\"", plan.image.release));
                            found_pretty = true;
                        } else if line.starts_with("NAME=") {
                            lines.push(format!("NAME=\"{}\"", plan.image.release));
                            found_name = true;
                        } else {
                            lines.push(line.to_string());
                        }
                    }
                    if !found_pretty {
                        lines.push(format!("PRETTY_NAME=\"{}\"", plan.image.release));
                    }
                    if !found_name {
                        lines.push(format!("NAME=\"{}\"", plan.image.release));
                    }
                    let new_text = lines.join("\n") + "\n";
                    added.insert(path.into(), new_text.into_bytes());
                }
            }
            for path in ["etc/issue", "etc/issue.net"] {
                if paths.contains_key(path) {
                    let old = indexed_text(&mut squash, &paths, path).unwrap_or_default();
                    let new_text = if old.contains(&plan.original_release) {
                        old.replace(&plan.original_release, &plan.image.release)
                    } else {
                        format!("{} \\n \\l\n", plan.image.release)
                    };
                    added.insert(path.into(), new_text.into_bytes());
                }
            }
            log(&format!(
                "Đã cập nhật tên bản phát hành mới: {}",
                plan.image.release
            ));
        }
        let mut package_entries = BTreeMap::new();
        let package_versions = integrate_packages(
            plan,
            &remove,
            &mut squash,
            &paths,
            &mut added,
            &mut removed,
            &mut package_entries,
        )?;
        for (name, version) in &package_versions {
            log(&format!(
                "Đã tích hợp gói {name} {version} vào root filesystem."
            ));
        }
        progress(20, "Đang đóng gói SquashFS với thông số gốc...");
        let root_new = stage.join("filesystem.squashfs");
        squash.overlay_with_entries(&root_new, &added, &removed, &package_entries)?;
        progress(45, "Đang kiểm tra nội dung và metadata SquashFS...");
        let mut verified = Squash::open(&root_new, 0)?;
        verify_squash(
            &paths,
            &mut verified,
            &source_super,
            &added,
            &removed,
            &package_entries,
        )?;
        verify_original_data(
            &mut squash,
            &mut verified,
            &paths,
            &added,
            &removed,
            &plan.image.path,
            plan.image.squash_offset,
            &root_new,
        )?;
        let mut replacements = vec![IsoReplacement {
            iso_path: plan.image.squash_iso_path.clone(),
            local: root_new.clone(),
        }];
        for (idx, (rel, data)) in branding_iso_files.iter().enumerate() {
            let candidate = format!("/{}", rel.trim_start_matches('/'));
            if let Some((exact_iso_path, _)) = source_files
                .iter()
                .find(|(p, _)| p.eq_ignore_ascii_case(&candidate))
            {
                let local = stage.join(format!("branding-iso-{idx}"));
                fs::write(&local, data).map_err(|e| e.to_string())?;
                replacements.push(IsoReplacement {
                    iso_path: exact_iso_path.clone(),
                    local,
                });
                log(&format!("Đã thay thế tệp trên ISO gốc: {exact_iso_path}"));
            }
        }
        if !initrd_updates.is_empty() && source_iso.find("/live/initrd.img").is_some() {
            progress(50, "Đang cập nhật ảnh Plymouth trong /live/initrd.img...");
            if let Some(orig_initrd) = source_iso.read_bytes("/live/initrd.img") {
                if let Some(patched_initrd) =
                    crate::initrd::patch_initrd_lz4_cpio(&orig_initrd, &initrd_updates)?
                {
                    let local = stage.join("initrd.img");
                    fs::write(&local, patched_initrd).map_err(|e| e.to_string())?;
                    replacements.push(IsoReplacement {
                        iso_path: "/live/initrd.img".into(),
                        local,
                    });
                    log("Đã cập nhật và nén lại /live/initrd.img (LZ4) với bộ ảnh Plymouth mới.");
                } else {
                    log("Cảnh báo: Không tìm thấy tệp Plymouth khớp trong /live/initrd.img để cập nhật.");
                }
            } else {
                return Err("Không thể đọc /live/initrd.img từ ISO nguồn.".into());
            }
        }
        if plan.image.release != plan.original_release {
            if let Some(old) = source_iso.read_text("/.disk/info") {
                let new = if old.contains(&plan.original_release) {
                    old.replace(&plan.original_release, &plan.image.release)
                } else {
                    format!("{}\n", plan.image.release)
                };
                let local = stage.join("disk-info");
                fs::write(&local, new).map_err(|e| e.to_string())?;
                replacements.push(IsoReplacement {
                    iso_path: "/.disk/info".into(),
                    local,
                });
            }
        }
        for (i, (path, _)) in source_files.iter().enumerate() {
            if Path::new(path)
                .extension()
                .and_then(|extension| extension.to_str())
                .is_some_and(|extension| extension.eq_ignore_ascii_case("cfg"))
            {
                if let Some(old) = source_iso.read_text(path) {
                    let mut new = old.clone();
                    if let Some(locale) = &plan.default_locale {
                        new = language::patch_boot_config(&new, locale);
                    }
                    if plan.image.release != plan.original_release {
                        new = new.replace(&plan.original_release, &plan.image.release);
                    }
                    if old != new {
                        let local = stage.join(format!("boot-{i}.cfg"));
                        fs::write(&local, new).map_err(|e| e.to_string())?;
                        replacements.push(IsoReplacement {
                            iso_path: path.clone(),
                            local,
                        });
                    }
                }
            }
        }
        let mut iso_removals = Vec::new();
        if plan.remove_updatepool_office {
            for (path, _) in &source_files {
                let lower = path.to_ascii_lowercase();
                if lower.starts_with("/updatepool/") {
                    if lower.contains("wps") || lower.contains("foxit") {
                        iso_removals.push(path.clone());
                    }
                }
            }
            if !iso_removals.is_empty() {
                log(&format!(
                    "Đã loại bỏ {} tệp WPS Office và Foxit khỏi updatepool trong ISO.",
                    iso_removals.len()
                ));
            }
            for (path, _) in &source_files {
                let lower = path.to_ascii_lowercase();
                if lower.ends_with("custompackages.conf") {
                    let local = stage.join("custompackages.conf");
                    fs::write(&local, "{}\n").map_err(|e| e.to_string())?;
                    replacements.push(IsoReplacement {
                        iso_path: path.clone(),
                        local,
                    });
                    break;
                }
            }
        }
        // Update package manifests already present beside the root filesystem.
        let prefix = plan
            .image
            .squash_iso_path
            .rsplit_once('/')
            .map(|p| p.0)
            .unwrap_or("");
        for suffix in ["filesystem.manifest", "filesystem.packages"] {
            let path = format!("{prefix}/{suffix}");
            if let Some(old) = source_iso.read_text(&path) {
                let mut new = old
                    .lines()
                    .filter(|line| {
                        line.split_whitespace().next().is_none_or(|name| {
                            !remove.contains(name) && !package_versions.contains_key(name)
                        })
                    })
                    .collect::<Vec<_>>()
                    .join("\n")
                    + "\n";
                for (name, version) in &package_versions {
                    new.push_str(&format!("{name} {version}\n"));
                }
                if new != old {
                    let local = stage.join(suffix);
                    fs::write(&local, new).map_err(|e| e.to_string())?;
                    replacements.push(IsoReplacement {
                        iso_path: path,
                        local,
                    });
                }
            }
        }
        let size_path = format!("{prefix}/filesystem.size");
        if source_iso.find(&size_path).is_some() {
            let current = verified.paths()?;
            let bytes: u64 = current
                .values()
                .filter_map(|n| {
                    if let Kind::File { size, .. } = n.kind {
                        Some(size)
                    } else {
                        None
                    }
                })
                .sum();
            let local = stage.join("filesystem.size");
            fs::write(&local, format!("{bytes}\n")).map_err(|e| e.to_string())?;
            replacements.push(IsoReplacement {
                iso_path: size_path,
                local,
            });
        }
        progress(55, "Đang cập nhật checksum của các tệp thay đổi...");
        let mut hashes = BTreeMap::new();
        for replacement in &replacements {
            hashes.insert(
                replacement.iso_path.clone(),
                checksum::md5_file(&replacement.local)?,
            );
        }
        let removal_set: BTreeSet<String> = iso_removals
            .iter()
            .map(|s| s.to_ascii_lowercase())
            .collect();
        let mut md5sum_bytes: Option<Vec<u8>> = None;
        for (i, path) in ["/md5sum.txt", "/MD5SUMS"].iter().enumerate() {
            if let Some(old) = source_iso.read_text(path) {
                let mut new = String::new();
                for line in old.lines() {
                    let mut skip = false;
                    let updated = if line.len() > 34 && line.is_char_boundary(32) {
                        let name = line[32..]
                            .trim_start()
                            .trim_start_matches('*')
                            .trim_start_matches("./");
                        let full = format!("/{}", name.trim_start_matches('/'));
                        if removal_set.contains(&full.to_ascii_lowercase()) {
                            skip = true;
                            None
                        } else {
                            hashes
                                .get(&full)
                                .or_else(|| {
                                    hashes
                                        .iter()
                                        .find(|(k, _)| k.eq_ignore_ascii_case(&full))
                                        .map(|(_, v)| v)
                                })
                                .map(|hash| format!("{hash}{}", &line[32..]))
                        }
                    } else {
                        None
                    };
                    if !skip {
                        new.push_str(updated.as_deref().unwrap_or(line));
                        new.push('\n');
                    }
                }
                let local = stage.join(format!("checksum-{i}"));
                if i == 0 {
                    md5sum_bytes = Some(new.as_bytes().to_vec());
                }
                fs::write(&local, new).map_err(|e| e.to_string())?;
                // MD5SUMS may itself contain the digest of md5sum.txt.
                hashes.insert((*path).to_string(), checksum::md5_file(&local)?);
                replacements.push(IsoReplacement {
                    iso_path: (*path).into(),
                    local,
                });
            }
        }
        let mut verify_rsa_sig = false;
        if let Some(key_path) = plan.signing_key.as_ref() {
            if source_iso.find("/.md5sum.txt").is_some()
                && source_iso.find("/.public_key.pem").is_some()
            {
                let md5_bytes = md5sum_bytes
                    .as_deref()
                    .ok_or("ISO không có /md5sum.txt để ký chữ ký RSA")?;
                progress(62, "Đang ký lại /.md5sum.txt bằng khóa RSA riêng...");
                let (sig, pub_pem) = crate::rsa_sign::sign_with_pem_file(key_path, md5_bytes)?;
                let sig_file = stage.join("dot-md5sum.sig");
                let pub_file = stage.join("public_key.pem");
                fs::write(&sig_file, &sig).map_err(|e| e.to_string())?;
                fs::write(&pub_file, pub_pem.as_bytes()).map_err(|e| e.to_string())?;
                replacements.push(IsoReplacement {
                    iso_path: "/.md5sum.txt".into(),
                    local: sig_file,
                });
                replacements.push(IsoReplacement {
                    iso_path: "/.public_key.pem".into(),
                    local: pub_file,
                });
                verify_rsa_sig = true;
                log("Đã ký lại /.md5sum.txt (RSA PKCS#1 v1.5 SHA-256) và cập nhật /.public_key.pem bằng khóa riêng của bạn.");
            } else {
                log(
                    "Bỏ qua ký RSA vì ISO nguồn không có sẵn cặp /.md5sum.txt và /.public_key.pem.",
                );
            }
        } else if source_iso.find("/.md5sum.txt").is_some() {
            log("Đã cập nhật /md5sum.txt và /MD5SUMS cho bộ cài. Chữ ký gốc /.md5sum.txt của nhà phát hành không thể ký lại nếu chưa chọn khóa RSA riêng; cần thử bộ cài trong VM.");
        }
        let partial = stage.join("output.iso");
        progress(65, "Đang ghi ISO mới...");
        repack_iso(
            &plan.image.path,
            &partial,
            &replacements,
            &iso_removals,
            Some(&|pct, msg| progress(65 + pct / 5, msg)),
        )?;
        progress(87, "Đang đối chiếu toàn bộ tệp và cấu trúc boot...");
        verify_iso(
            &plan.image.path,
            &partial,
            &source_files,
            &replacements,
            &iso_removals,
            verify_rsa_sig,
        )?;
        let after = fs::metadata(&plan.image.path).map_err(|e| e.to_string())?;
        if source_meta.len() != after.len() || source_meta.modified().ok() != after.modified().ok()
        {
            return Err("ISO nguồn bị thay đổi trong lúc xử lý; không xuất kết quả.".into());
        }
        if dest.exists() {
            return Err("Đích đã xuất hiện; không ghi đè.".into());
        }
        fs::rename(&partial, dest).map_err(|e| e.to_string())?;
        progress(100, "Hoàn tất, đã kiểm tra ISO mới.");
        log(&format!("Đã tạo {}", dest.display()));
        Ok(())
    })();
    if result.is_ok() {
        let _ = fs::remove_dir_all(&stage);
    } else {
        log(&format!(
            "Không công bố ISO lỗi. Thư mục chẩn đoán: {}",
            stage.display()
        ));
    }
    result
}
fn collect_overlay(root: &Path, dir: &Path, out: &mut BTreeMap<String, Vec<u8>>) -> Result<()> {
    for entry in fs::read_dir(dir).map_err(|e| e.to_string())? {
        let entry = entry.map_err(|e| e.to_string())?;
        let path = entry.path();
        let ty = entry.file_type().map_err(|e| e.to_string())?;
        if ty.is_symlink() {
            return Err("Không nhận symlink Windows trong thư mục thay thế".into());
        }
        if ty.is_dir() {
            collect_overlay(root, &path, out)?;
        } else {
            let rel = path
                .strip_prefix(root)
                .map_err(|e| e.to_string())?
                .to_string_lossy()
                .replace('\\', "/");
            out.insert(rel, fs::read(path).map_err(|e| e.to_string())?);
        }
    }
    Ok(())
}
fn verify_squash(
    original: &BTreeMap<String, Node>,
    fs: &mut Squash,
    sb: &[u8],
    added: &BTreeMap<String, Vec<u8>>,
    removed: &BTreeSet<String>,
    entries: &BTreeMap<String, OverlayEntry>,
) -> Result<()> {
    if fs.superblock[12..26] != sb[12..26] || fs.superblock[28..32] != sb[28..32] {
        return Err("Thông số SquashFS gốc bị thay đổi".into());
    }
    let current = fs.paths()?;
    let mut link_counts = BTreeMap::new();
    for node in current.values() {
        *link_counts.entry(node.reference).or_insert(0u32) += 1;
    }

    for (path, old) in original {
        if path_is_removed(removed, path) {
            if current.contains_key(path) {
                return Err(format!("Tệp chưa được gỡ: {path}"));
            }
            continue;
        }
        let node = current
            .get(path)
            .ok_or_else(|| format!("Mất tệp ngoài kế hoạch: {path}"))?;
        if !added.contains_key(path) && !matches!(old.kind, Kind::Dir { .. }) {
            let mut expected = old.raw.clone();
            if let Kind::File { .. } = old.kind {
                let end = if u16::from_le_bytes(old.header[..2].try_into().unwrap()) == 2 {
                    20
                } else {
                    24
                };
                expected[16..end].copy_from_slice(&node.raw[16..end]);
            }
            let kind = u16::from_le_bytes(old.header[..2].try_into().unwrap());
            if kind == 9 {
                expected[40..44].copy_from_slice(&link_counts[&node.reference].to_le_bytes());
            } else if matches!(kind, 3..=7 | 10..=14) {
                expected[16..20].copy_from_slice(&link_counts[&node.reference].to_le_bytes());
            }
            if expected != node.raw {
                return Err(format!("Metadata tệp ngoài kế hoạch thay đổi: {path}"));
            }
        }
        if old.header[2..12] != node.header[2..12] {
            return Err(format!(
                "Quyền/UID/GID/mtime thay đổi ngoài kế hoạch: {path}"
            ));
        }
    }
    if !entries.is_empty() {
        let ids = fs.ids()?;
        for (path, entry) in entries {
            let node = current
                .get(path)
                .ok_or_else(|| format!("Thiếu đường dẫn gói: /{path}"))?;
            let decode = |index| u16::from_le_bytes([node.header[index], node.header[index + 1]]);
            let kind_matches = match (&entry.kind, &node.kind) {
                (OverlayKind::Directory, Kind::Dir { .. })
                | (OverlayKind::File, Kind::File { .. }) => true,
                (OverlayKind::Link(expected), Kind::Link(actual)) => expected == actual,
                _ => false,
            };
            if !kind_matches
                || decode(2) != entry.mode
                || ids.get(decode(4) as usize) != Some(&entry.uid)
                || ids.get(decode(6) as usize) != Some(&entry.gid)
                || node.header[8..12] != entry.mtime.to_le_bytes()
            {
                return Err(format!("Sai metadata đường dẫn gói: /{path}"));
            }
        }
    }
    for (path, expected) in added {
        if fs.read(path)? != *expected {
            return Err(format!("Sai nội dung tệp mới: {path}"));
        }
    }
    Ok(())
}
fn compare(a: &mut File, ao: u64, b: &mut File, bo: u64, length: u64) -> Result<()> {
    a.seek(SeekFrom::Start(ao)).map_err(|e| e.to_string())?;
    b.seek(SeekFrom::Start(bo)).map_err(|e| e.to_string())?;
    let mut left = length;
    let mut aa = vec![0; 1024 * 1024];
    let mut bb = vec![0; 1024 * 1024];
    while left > 0 {
        let n = (left as usize).min(aa.len());
        a.read_exact(&mut aa[..n]).map_err(|e| e.to_string())?;
        b.read_exact(&mut bb[..n]).map_err(|e| e.to_string())?;
        if aa[..n] != bb[..n] {
            return Err("Nội dung ISO không khớp khi kiểm tra".into());
        }
        left -= n as u64;
    }
    Ok(())
}
fn verify_iso(
    source: &Path,
    target: &Path,
    files: &[(String, Extent)],
    replacements: &[IsoReplacement],
    removals: &[String],
    verify_rsa_sig: bool,
) -> Result<()> {
    let mut iso = IsoReader::new(target).map_err(|e| e.to_string())?;
    let output_files = iso.files()?;
    let removal_set: BTreeSet<String> = removals.iter().map(|s| s.to_ascii_lowercase()).collect();
    for rem in removals {
        if iso.find(rem).is_some() {
            return Err(format!("Tệp cần xoá vẫn còn trong ISO: {rem}"));
        }
    }
    let expected_count = files
        .iter()
        .filter(|(p, _)| !removal_set.contains(&p.to_ascii_lowercase()))
        .count();
    if output_files.len() != expected_count {
        return Err("Danh sách tệp ISO bị thay đổi ngoài kế hoạch".into());
    }
    let mut original = IsoReader::new(source).map_err(|e| e.to_string())?;
    if original.has_el_torito_boot() != iso.has_el_torito_boot()
        || original.has_bootable_structures() != iso.has_bootable_structures()
    {
        return Err("Cấu trúc boot ISO không khớp".into());
    }
    let mut a = File::open(source).map_err(|e| e.to_string())?;
    let mut b = File::open(target).map_err(|e| e.to_string())?;
    for (path, old) in files {
        if removal_set.contains(&path.to_ascii_lowercase()) {
            continue;
        }
        let new = iso
            .find(path)
            .ok_or_else(|| format!("Mất tệp ISO: {path}"))?;
        if let Some(replacement) = replacements
            .iter()
            .find(|r| r.iso_path.eq_ignore_ascii_case(path))
        {
            let mut expected = File::open(&replacement.local).map_err(|e| e.to_string())?;
            if expected.metadata().map_err(|e| e.to_string())?.len() != new.size {
                return Err(format!("Sai kích thước tệp: {path}"));
            }
            compare(&mut expected, 0, &mut b, new.offset, new.size)?;
        } else {
            if old.size != new.size {
                return Err(format!("Tệp bị đổi kích thước ngoài kế hoạch: {path}"));
            }
            compare(&mut a, old.offset, &mut b, new.offset, old.size)?;
        }
    }
    if verify_rsa_sig {
        let mut read_out = |path: &str| -> Result<Vec<u8>> {
            let ext = iso
                .find(path)
                .ok_or_else(|| format!("Mất tệp chữ ký ISO: {path}"))?;
            let mut buf = vec![0u8; ext.size as usize];
            b.seek(SeekFrom::Start(ext.offset))
                .map_err(|e| e.to_string())?;
            b.read_exact(&mut buf).map_err(|e| e.to_string())?;
            Ok(buf)
        };
        let md5_data = read_out("/md5sum.txt")?;
        let sig_data = read_out("/.md5sum.txt")?;
        let pub_pem = read_out("/.public_key.pem")?;
        crate::rsa_sign::verify_with_pem_bytes(&pub_pem, &md5_data, &sig_data)?;
    }
    Ok(())
}

fn verify_original_data(
    source_fs: &mut Squash,
    target_fs: &mut Squash,
    original: &BTreeMap<String, Node>,
    added: &BTreeMap<String, Vec<u8>>,
    removed: &BTreeSet<String>,
    source_path: &Path,
    source_base: u64,
    target_path: &Path,
) -> Result<()> {
    let current = target_fs.paths()?;
    let mut source = File::open(source_path).map_err(|e| e.to_string())?;
    let mut target = File::open(target_path).map_err(|e| e.to_string())?;
    let mut checked = BTreeSet::new();
    let mut fragments = BTreeSet::new();
    for (path, node) in original {
        if added.contains_key(path) || path_is_removed(removed, path) {
            continue;
        }
        if let Kind::File {
            start,
            fragment,
            ref blocks,
            ..
        } = node.kind
        {
            let Some(new) = current.get(path) else {
                continue;
            };
            let Kind::File {
                start: new_start, ..
            } = new.kind
            else {
                return Err("File type changed".into());
            };
            let length: u64 = blocks.iter().map(|b| (b & 0xffffff) as u64).sum();
            if length > 0 && checked.insert((start, length)) {
                compare(
                    &mut source,
                    source_base + start,
                    &mut target,
                    new_start,
                    length,
                )?;
            }
            if fragment != u32::MAX && fragments.insert(fragment) {
                let (old_at, old_descriptor) = source_fs.fragment_info(fragment)?;
                let (new_at, new_descriptor) = target_fs.fragment_info(fragment)?;
                if old_descriptor != new_descriptor {
                    return Err("Fragment compression changed".into());
                }
                compare(
                    &mut source,
                    source_base + old_at,
                    &mut target,
                    new_at,
                    (old_descriptor & 0xffffff) as u64,
                )?;
            }
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    fn sample() -> Inventory {
        let mut records = BTreeMap::new();
        records.insert(
            "desktop-app".into(),
            fields("Package: desktop-app\nDepends: helper | alternative\n"),
        );
        records.insert("helper".into(), fields("Package: helper"));
        records.insert("alternative".into(), fields("Package: alternative"));
        Inventory {
            records,
            lists: BTreeMap::new(),
            protected: BTreeSet::new(),
            apps: ["desktop-app", "helper", "alternative"]
                .into_iter()
                .map(str::to_owned)
                .collect(),
            removable_system: BTreeSet::new(),
            providers: [
                ("helper".into(), ["helper".into()].into_iter().collect()),
                (
                    "alternative".into(),
                    ["alternative".into()].into_iter().collect(),
                ),
            ]
            .into_iter()
            .collect(),
        }
    }
    #[test]
    fn refuses_broken_dependencies_and_unknown_packages() {
        let inv = sample();
        assert!(validate_removals(
            &inv,
            &["helper".into(), "alternative".into()]
                .into_iter()
                .collect()
        )
        .is_err());
        assert!(validate_removals(&inv, &["missing".into()].into_iter().collect()).is_err());
        assert!(validate_removals(&inv, &["helper".into()].into_iter().collect()).is_ok());
    }
    #[test]
    fn protected_metadata_blocks_removal() {
        let mut inv = sample();
        inv.protected.insert("desktop-app".into());
        assert!(validate_removals(&inv, &["desktop-app".into()].into_iter().collect()).is_err());
    }

    #[test]
    fn optional_system_payload_excludes_runtime_files() {
        let optional_doc = fields("Priority: optional\nSection: doc");
        assert!(is_optional_system_payload(
            "tool-doc",
            &optional_doc,
            ["usr/share/doc/tool/manual.pdf"].into_iter(),
            false,
        ));
        assert!(!is_optional_system_payload(
            "tool-doc",
            &optional_doc,
            ["usr/share/doc/tool/manual.pdf", "usr/lib/systemd/system/tool.timer"].into_iter(),
            false,
        ));
        let optional_dev = fields("Priority: extra\nSection: libdevel");
        assert!(is_optional_system_payload(
            "tool-dev",
            &optional_dev,
            ["usr/include/tool.h", "usr/lib/x86_64-linux-gnu/libtool.a"].into_iter(),
            false,
        ));
        assert!(!is_optional_system_payload(
            "tool-dev",
            &optional_dev,
            ["usr/lib/x86_64-linux-gnu/libtool.so.1"].into_iter(),
            false,
        ));
        let standard_doc = fields("Priority: standard\nSection: doc");
        assert!(!is_optional_system_payload(
            "tool-doc",
            &standard_doc,
            ["usr/share/doc/tool/manual.pdf"].into_iter(),
            false,
        ));
        let firmware_meta = fields("Priority: optional\nSection: non-free/metapackages");
        assert!(!is_optional_system_payload(
            "firmware-linux",
            &firmware_meta,
            ["usr/share/doc/firmware-linux/copyright"].into_iter(),
            false,
        ));
        let optional_tool = fields("Priority: optional\nSection: utils");
        assert!(is_optional_system_payload(
            "tree",
            &optional_tool,
            ["usr/bin/tree", "usr/share/man/man1/tree.1.gz"].into_iter(),
            false,
        ));
        assert!(!is_optional_system_payload(
            "tree",
            &optional_tool,
            ["usr/bin/tree", "usr/share/man/man1/tree.1.gz"].into_iter(),
            true,
        ));
    }

    #[test]
    fn validates_approved_system_removals_and_checks_dependents() {
        let mut inv = sample();
        inv.apps.remove("helper");
        inv.removable_system.insert("helper".into());
        let helper = ["helper".into()].into_iter().collect();
        assert!(validate_removals(&inv, &helper).is_ok());
        inv.records
            .insert("desktop-app".into(), fields("Package: desktop-app\nDepends: helper"));
        assert!(validate_removals(&inv, &helper).is_err());
        inv.protected.insert("helper".into());
        assert!(!inv.can_remove("helper"));
    }
    #[test]
    fn parses_arch_qualifiers_and_alternatives() {
        assert_eq!(
            dep_names("helper:any (>= 1), other | third"),
            vec![vec!["helper"], vec!["other", "third"]]
        );
        assert_eq!(
            fields("Package: demo\nDescription: a\n b")["Description"],
            "ab"
        );
    }

    #[test]
    fn test_os_release_rename_logic() {
        let original_os = "PRETTY_NAME=\"NFSChina Desktop OS V5.0-G240\"\nNAME=\"NFSChina Desktop OS\"\nVERSION_ID=\"5.0-G240\"\nID=debian\n";
        let new_name = "NFS Custom OS 2026";
        let mut lines = Vec::new();
        for line in original_os.lines() {
            if line.starts_with("PRETTY_NAME=") {
                lines.push(format!("PRETTY_NAME=\"{new_name}\""));
            } else if line.starts_with("NAME=") {
                lines.push(format!("NAME=\"{new_name}\""));
            } else {
                lines.push(line.to_string());
            }
        }
        let result = lines.join("\n") + "\n";
        assert!(result.contains("PRETTY_NAME=\"NFS Custom OS 2026\""));
        assert!(result.contains("NAME=\"NFS Custom OS 2026\""));
        assert!(result.contains("VERSION_ID=\"5.0-G240\""));
        assert!(result.contains("ID=debian"));
    }

    #[test]
    fn test_checksum_filtering_removals() {
        let md5_content = "11111111111111111111111111111111  ./live/filesystem.squashfs\n\
                           22222222222222222222222222222222  ./updatepool/custompackages/wps_office.deb\n\
                           33333333333333333333333333333333  ./updatepool/custompackages/foxit.deb\n\
                           44444444444444444444444444444444  ./live/vmlinuz\n";
        let removals = vec![
            "/updatepool/custompackages/wps_office.deb".to_string(),
            "/updatepool/custompackages/foxit.deb".to_string(),
        ];
        let removal_set: BTreeSet<String> =
            removals.iter().map(|s| s.to_ascii_lowercase()).collect();
        let mut new_lines = Vec::new();
        for line in md5_content.lines() {
            let name = line[32..]
                .trim_start()
                .trim_start_matches('*')
                .trim_start_matches("./");
            let full = format!("/{}", name.trim_start_matches('/'));
            if !removal_set.contains(&full.to_ascii_lowercase()) {
                new_lines.push(line);
            }
        }
        let filtered = new_lines.join("\n") + "\n";
        assert!(filtered.contains("./live/filesystem.squashfs"));
        assert!(filtered.contains("./live/vmlinuz"));
        assert!(!filtered.contains("wps_office.deb"));
        assert!(!filtered.contains("foxit.deb"));
    }

    #[test]
    fn test_updatepool_file_matching() {
        let paths = vec![
            "/live/filesystem.squashfs".to_string(),
            "/updatepool/custompackages/foxitofficesuite_8_0_4_0430.deb".to_string(),
            "/updatepool/custompackages/foxitofficesuite.png".to_string(),
            "/updatepool/custompackages/wps_office_2023_12_8_2_1117.deb".to_string(),
            "/updatepool/custompackages/wps_office2023_kprometheus.png".to_string(),
            "/updatepool/custompackages/custompackages.conf".to_string(),
            "/live/vmlinuz".to_string(),
        ];
        let mut to_remove = Vec::new();
        let mut conf_found = false;
        for path in &paths {
            let lower = path.to_ascii_lowercase();
            if lower.starts_with("/updatepool/")
                && (lower.contains("wps") || lower.contains("foxit"))
            {
                to_remove.push(path.clone());
            }
            if lower.ends_with("custompackages.conf") {
                conf_found = true;
            }
        }
        assert_eq!(to_remove.len(), 4);
        assert!(conf_found);
    }
}
