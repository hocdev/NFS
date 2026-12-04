use crate::squash::native::{OverlayEntry, OverlayKind};
use debversion::Version;
use std::collections::BTreeMap;
use std::io::{Cursor, Read};

type Result<T> = std::result::Result<T, String>;
const LIMIT: usize = 512 * 1024 * 1024;

pub struct Package {
    pub control: String,
    pub info: BTreeMap<String, Vec<u8>>,
    pub entries: BTreeMap<String, (OverlayEntry, Vec<u8>)>,
}

fn unpack(name: &str, data: &[u8]) -> Result<Vec<u8>> {
    let reader: Box<dyn Read + '_> = match name.split_once(".tar").map(|(_, suffix)| suffix) {
        Some("") => Box::new(data),
        Some(".xz") => return crate::xz::decode(data, LIMIT),
        Some(".gz") => Box::new(flate2::read::MultiGzDecoder::new(data)),
        Some(".zst") => {
            Box::new(zstd::stream::read::Decoder::new(data).map_err(|e| e.to_string())?)
        }
        _ => return Err(format!("Định dạng nén DEB chưa hỗ trợ: {name}")),
    };
    let mut output = Vec::new();
    reader
        .take(LIMIT as u64 + 1)
        .read_to_end(&mut output)
        .map_err(|e| e.to_string())?;
    if output.len() > LIMIT {
        return Err(format!("Thành phần DEB vượt quá giới hạn giải nén: {name}"));
    }
    Ok(output)
}

fn archive_path(raw: &[u8]) -> Result<String> {
    let path = std::str::from_utf8(raw).map_err(|e| e.to_string())?;
    let path = path.trim_start_matches("./").trim_end_matches('/');
    if path == "." {
        return Ok(String::new());
    }
    if !path.is_empty()
        && path.split('/').any(|part| {
            matches!(part, "" | "." | "..")
                || part.len() > 256
                || part.contains(['\\', ':'])
                || part.chars().any(char::is_control)
        })
    {
        return Err(format!("Đường dẫn không hợp lệ trong DEB: {path}"));
    }
    Ok(path.into())
}

pub fn read(bytes: &[u8]) -> Result<Package> {
    let mut remaining = bytes
        .strip_prefix(b"!<arch>\n")
        .ok_or("Không phải gói Debian")?;
    let mut control = None;
    let mut data = None;
    let mut debian = false;
    while !remaining.is_empty() {
        let header = remaining.get(..60).ok_or("Thiếu header DEB")?;
        if &header[58..] != b"`\n" {
            return Err("Header DEB không hợp lệ".into());
        }
        let name = std::str::from_utf8(&header[..16])
            .map_err(|e| e.to_string())?
            .trim()
            .trim_end_matches('/');
        let size: usize = std::str::from_utf8(&header[48..58])
            .map_err(|e| e.to_string())?
            .trim()
            .parse()
            .map_err(|_| "Kích thước thành phần DEB không hợp lệ")?;
        remaining = &remaining[60..];
        let member = remaining.get(..size).ok_or("Thành phần DEB bị cắt cụt")?;
        match name {
            "debian-binary" if member == b"2.0\n" => debian = true,
            name if name.starts_with("control.tar") && control.is_none() => {
                control = Some(unpack(name, member)?)
            }
            name if name.starts_with("data.tar") && data.is_none() => {
                data = Some(unpack(name, member)?)
            }
            name if name.starts_with('_') => {}
            _ => return Err(format!("Thành phần DEB không được hỗ trợ: {name}")),
        }
        remaining = remaining
            .get(size + size % 2..)
            .ok_or("Thiếu byte đệm DEB")?;
    }
    if !debian {
        return Err("Thiếu debian-binary 2.0".into());
    }
    let mut control_files = BTreeMap::new();
    let mut archive = tar::Archive::new(Cursor::new(control.ok_or("Thiếu control.tar")?));
    for item in archive.entries().map_err(|e| e.to_string())? {
        let mut item = item.map_err(|e| e.to_string())?;
        let name = archive_path(&item.path_bytes())?;
        if name.is_empty() && item.header().entry_type().is_dir() {
            continue;
        }
        if !item.header().entry_type().is_file() || name.contains('/') {
            return Err(format!("Tệp control không được hỗ trợ: {name}"));
        }
        if matches!(
            name.as_str(),
            "preinst" | "postinst" | "prerm" | "postrm" | "config" | "triggers"
        ) {
            return Err(format!(
                "Gói có script hoặc khai báo trigger {name}, chưa hỗ trợ tích hợp offline"
            ));
        }
        let mut content = Vec::new();
        item.read_to_end(&mut content).map_err(|e| e.to_string())?;
        if control_files.insert(name.clone(), content).is_some() {
            return Err(format!("Trùng tệp control: {name}"));
        }
    }
    let control = String::from_utf8(
        control_files
            .remove("control")
            .ok_or("Thiếu metadata control")?,
    )
    .map_err(|e| e.to_string())?
    .replace("\r\n", "\n");
    if control.trim_end().contains("\n\n")
        || control
            .lines()
            .any(|line| line.starts_with("Status:") || line.starts_with("Conffiles:"))
    {
        return Err("Metadata control không hợp lệ".into());
    }
    let mut entries = BTreeMap::new();
    let mut archive = tar::Archive::new(Cursor::new(data.ok_or("Thiếu data.tar")?));
    for item in archive.entries().map_err(|e| e.to_string())? {
        let mut item = item.map_err(|e| e.to_string())?;
        let path = archive_path(&item.path_bytes())?;
        let header = item.header();
        let kind = header.entry_type();
        if path.is_empty() && kind.is_dir() {
            continue;
        }
        if path.is_empty()
            || (path == "var/lib/dpkg" || path.starts_with("var/lib/dpkg/"))
            || (path == "usr/share/isolite" || path.starts_with("usr/share/isolite/"))
        {
            return Err(format!("Đường dẫn dành riêng: /{path}"));
        }
        let mode = (header.mode().map_err(|e| e.to_string())? & 0o7777) as u16;
        let uid =
            u32::try_from(header.uid().map_err(|e| e.to_string())?).map_err(|e| e.to_string())?;
        let gid =
            u32::try_from(header.gid().map_err(|e| e.to_string())?).map_err(|e| e.to_string())?;
        let mtime =
            u32::try_from(header.mtime().map_err(|e| e.to_string())?).map_err(|e| e.to_string())?;
        let mut content = Vec::new();
        let kind = if kind.is_file() {
            item.read_to_end(&mut content).map_err(|e| e.to_string())?;
            OverlayKind::File
        } else if kind.is_dir() {
            OverlayKind::Directory
        } else if kind.is_symlink() {
            let target = item.link_name_bytes().ok_or("Thiếu đích symlink")?;
            let target = std::str::from_utf8(&target).map_err(|e| e.to_string())?;
            if target.is_empty() || target.contains('\0') {
                return Err(format!("Đích symlink không hợp lệ: {path}"));
            }
            OverlayKind::Link(target.into())
        } else {
            return Err(format!("Loại tệp TAR chưa hỗ trợ: {path}"));
        };
        if entries
            .insert(
                path.clone(),
                (
                    OverlayEntry {
                        kind,
                        mode,
                        uid,
                        gid,
                        mtime,
                    },
                    content,
                ),
            )
            .is_some()
        {
            return Err(format!("Trùng đường dẫn trong DEB: {path}"));
        }
    }
    Ok(Package {
        control,
        info: control_files,
        entries,
    })
}

pub fn relation<'a>(
    input: &'a str,
    architecture: &str,
) -> Result<(&'a str, Option<(&'a str, Version)>)> {
    let (name, constraint) = input
        .trim()
        .split_once('(')
        .map_or((input.trim(), None), |(name, constraint)| {
            (name.trim(), Some(constraint.trim()))
        });
    let name = match name.split_once(':') {
        Some((name, qualifier))
            if matches!(qualifier, "native" | "any") || qualifier == architecture =>
        {
            name
        }
        Some(_) => return Err(format!("Kiến trúc phụ thuộc chưa hỗ trợ: {input}")),
        None => name,
    };
    if !valid_name(name) {
        return Err(format!("Quan hệ DEB không hợp lệ: {input}"));
    }
    let constraint = if let Some(raw) = constraint {
        let mut tokens = raw
            .strip_suffix(')')
            .ok_or("Thiếu dấu đóng trong quan hệ DEB")?
            .split_whitespace();
        let operation = tokens.next().ok_or("Thiếu toán tử DEB")?;
        let version = tokens.next().ok_or("Thiếu phiên bản DEB")?;
        if !matches!(operation, "<<" | "<=" | "=" | ">=" | ">>") || tokens.next().is_some() {
            return Err(format!("Quan hệ phiên bản không hợp lệ: {input}"));
        }
        Some((
            operation,
            version.parse::<Version>().map_err(|e| e.to_string())?,
        ))
    } else {
        None
    };
    Ok((name, constraint))
}

pub fn valid_name(name: &str) -> bool {
    name.len() >= 2
        && name.as_bytes()[0].is_ascii_alphanumeric()
        && name.bytes().all(|b| {
            b.is_ascii_lowercase() || b.is_ascii_digit() || matches!(b, b'+' | b'.' | b'-')
        })
}

pub fn matches_version(constraint: &Option<(&str, Version)>, version: Option<&Version>) -> bool {
    match (constraint, version) {
        (None, _) => true,
        (Some((operation, required)), Some(actual)) => match *operation {
            "<<" => actual < required,
            "<=" => actual <= required,
            "=" => actual == required,
            ">=" => actual >= required,
            ">>" => actual > required,
            _ => false,
        },
        (Some(_), None) => false,
    }
}
