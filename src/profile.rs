use crate::types::Plan;
use serde::{Deserialize, Serialize};
use std::collections::BTreeSet;
use std::fs;
use std::io::{self, Write};
use std::path::{self, Path, PathBuf};

#[derive(Debug, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename = "isolite-profile", rename_all = "kebab-case")]
pub struct Profile {
    pub iso: PathBuf,
    pub release: String,
    #[serde(rename = "remove", default)]
    pub removals: BTreeSet<String>,
    #[serde(rename = "add-deb", default)]
    pub debs: Vec<PathBuf>,
    #[serde(rename = "replace", default)]
    pub replacements: Vec<Replacement>,
    #[serde(rename = "add-locale", default)]
    pub locales: BTreeSet<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub default_locale: Option<String>,
    #[serde(rename = "add-language-deb", default)]
    pub language_debs: Vec<PathBuf>,
    pub clean_flatpak: bool,
    pub remove_updatepool_office: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub signing_key: Option<PathBuf>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub branding_dir: Option<PathBuf>,
}

#[derive(Debug, PartialEq, Eq, Deserialize, Serialize)]
pub struct Replacement {
    #[serde(rename = "@package")]
    pub package: String,
    pub folder: PathBuf,
}

fn profile_path(path: impl AsRef<Path>) -> io::Result<PathBuf> {
    let absolute = path::absolute(path)?;
    #[cfg(windows)]
    if let (Some(path), Some(path::Component::Prefix(prefix))) =
        (absolute.to_str(), absolute.components().next())
    {
        match prefix.kind() {
            path::Prefix::VerbatimDisk(_) => {
                if let Some(path) = path.strip_prefix(r"\\?\") {
                    return Ok(path.into());
                }
            }
            path::Prefix::VerbatimUNC(..) => {
                if let Some(path) = path.strip_prefix(r"\\?\UNC\") {
                    return Ok(format!(r"\\{path}").into());
                }
            }
            _ => {}
        }
    }
    Ok(absolute)
}

impl Profile {
    pub fn from_plan(plan: Plan) -> io::Result<Self> {
        Ok(Self {
            iso: profile_path(plan.image.path)?,
            release: plan.image.release,
            removals: plan.remove,
            debs: plan
                .debs
                .into_iter()
                .map(profile_path)
                .collect::<io::Result<_>>()?,
            replacements: plan
                .replaced_folders
                .into_iter()
                .map(|(package, folder)| {
                    Ok(Replacement {
                        package,
                        folder: profile_path(folder)?,
                    })
                })
                .collect::<io::Result<_>>()?,
            locales: plan.locales.into_iter().collect(),
            default_locale: plan.default_locale,
            language_debs: plan
                .language_debs
                .into_iter()
                .map(profile_path)
                .collect::<io::Result<_>>()?,
            clean_flatpak: plan.clean_flatpak,
            remove_updatepool_office: plan.remove_updatepool_office,
            signing_key: plan.signing_key.map(profile_path).transpose()?,
            branding_dir: plan.branding_dir.map(profile_path).transpose()?,
        })
    }

    pub fn load(path: &Path) -> io::Result<Option<Self>> {
        let xml = match fs::read_to_string(path) {
            Ok(xml) => xml,
            Err(err) if err.kind() == io::ErrorKind::NotFound => return Ok(None),
            Err(err) => return Err(err),
        };
        quick_xml::de::from_str(&xml)
            .map(Some)
            .map_err(|err| io::Error::new(io::ErrorKind::InvalidData, err))
    }

    pub fn save(&self, path: &Path) -> io::Result<()> {
        let mut xml = String::from("<?xml version=\"1.0\" encoding=\"UTF-8\"?>\n");
        let mut serializer = quick_xml::se::Serializer::new(&mut xml);
        serializer.indent(' ', 2);
        self.serialize(serializer)
            .map_err(|err| io::Error::new(io::ErrorKind::InvalidData, err))?;

        let mut file = tempfile::NamedTempFile::new_in(path.parent().unwrap_or(Path::new(".")))?;
        writeln!(file, "{xml}")?;
        file.as_file().sync_all()?;
        file.persist(path)?;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn profile_round_trip_and_overwrite_preserve_selections() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join(".isolite-profile.xml");
        assert_eq!(Profile::load(&path).unwrap(), None);

        let mut saved = Profile {
            iso: dir.path().join("Ảnh & dữ liệu.iso"),
            release: "NFS <Tiếng Việt> & English".into(),
            removals: ["foo".to_string(), "bar".to_string()].into(),
            debs: vec![
                dir.path().join("gói & một.deb"),
                dir.path().join("gói hai.deb"),
            ],
            replacements: vec![
                Replacement {
                    package: "app".into(),
                    folder: dir.path().join("Thư mục & dữ liệu"),
                },
                Replacement {
                    package: "other".into(),
                    folder: dir.path().join("edit"),
                },
            ],
            locales: ["vi_VN.UTF-8".to_string(), "ja_JP.UTF-8".to_string()].into(),
            default_locale: Some("vi_VN.UTF-8".into()),
            language_debs: vec![dir.path().join("dịch.deb")],
            clean_flatpak: true,
            remove_updatepool_office: false,
            signing_key: Some(dir.path().join("key.pem")),
            branding_dir: Some(dir.path().join("branding")),
        };
        saved.save(&path).unwrap();
        assert_eq!(Profile::load(&path).unwrap().as_ref(), Some(&saved));

        saved.removals.clear();
        saved.debs.clear();
        saved.replacements.clear();
        saved.locales.clear();
        saved.default_locale = None;
        saved.language_debs.clear();
        saved.signing_key = None;
        saved.branding_dir = None;
        let second = dir.path().join("Cấu hình khác.xml");
        saved.save(&second).unwrap();
        assert_eq!(Profile::load(&second).unwrap().as_ref(), Some(&saved));
        assert_eq!(Profile::load(&path).unwrap().unwrap().removals.len(), 2);

        saved.save(&path).unwrap();
        assert_eq!(Profile::load(&path).unwrap().as_ref(), Some(&saved));

        fs::write(&path, "<isolite-profile><iso>").unwrap();
        assert_eq!(
            Profile::load(&path).unwrap_err().kind(),
            io::ErrorKind::InvalidData
        );
    }

    #[cfg(windows)]
    #[test]
    fn profile_paths_drop_windows_verbatim_prefixes() {
        assert_eq!(
            profile_path(r"\\?\C:\NFS\branding_edit").unwrap().as_os_str(),
            r"C:\NFS\branding_edit",
        );
        assert_eq!(
            profile_path(r"\\?\UNC\server\share\app.deb").unwrap().as_os_str(),
            r"\\server\share\app.deb",
        );
        assert_eq!(
            profile_path(r"C:\NFS\source.iso").unwrap().as_os_str(),
            r"C:\NFS\source.iso",
        );
    }
}
