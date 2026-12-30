//! Python packages in virtual environments, and the lockfiles that name them.

use crate::dotenv::percent_decode;
use crate::fsx;
use crate::path::{canonical, leads_into, normalize};
use crate::policy;
use crate::relocate::Needles;
use anyhow::Result;
use serde_json::Value;
use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};

/// A package in an environment.
pub struct Package {
    /// As lockfiles write it.
    pub name: String,
    pub version: String,
    /// The directory in which its installer has written down what it did.
    record: PathBuf,
    /// When it was installed.
    pub time: i128,
}

impl Package {
    /// The directory of the checkout `top` that it is a copy of. If Python takes the code from there, it is none.
    pub fn copied_from(&self, top: &Path) -> Option<PathBuf> {
        self.origin(top).filter(|(_, is_editable)| !is_editable).map(|(dir, _)| dir)
    }

    /// The directory of the checkout `top` that it was installed from, and whether Python takes the code from there.
    fn origin(&self, top: &Path) -> Option<(PathBuf, bool)> {
        let origin: Value = serde_json::from_slice(&std::fs::read(self.record.join("direct_url.json")).ok()?).ok()?;
        let path = percent_decode(origin["url"].as_str()?.strip_prefix("file://")?);
        // On Windows, a slash is in front of the drive.
        let path = if cfg!(windows) { path.trim_start_matches('/') } else { &path };
        let dir = canonical(Path::new(path)).ok()?;
        let dir = dir.strip_prefix(canonical(top).ok()?).ok()?.to_path_buf();
        Some((dir, origin["dir_info"]["editable"] == true))
    }

    /// What its installer has brought into an environment.
    fn files(&self) -> Vec<PathBuf> {
        let list = std::fs::read_to_string(self.record.join("RECORD")).unwrap_or_default();
        // The hash and the size of a file follow its path.
        let paths = list.lines().filter_map(|line| line.rsplitn(3, ',').nth(2));
        paths.map(|path| normalize(&self.record.with_file_name(path.trim_matches('"')))).collect()
    }

    /// Deletes what its installer has brought into an environment, but nothing behind a link. Not every environment has pip,
    /// which does the same.
    pub fn uninstall(&self, venv: &Path) -> Result<()> {
        let is_inside = |file: &PathBuf| file.strip_prefix(venv).is_ok_and(|path| fsx::is_within(venv, path));
        if !is_inside(&self.record) {
            return Ok(());
        }
        let place = self.record.parent().unwrap_or(venv);
        let mut dirs = BTreeSet::new();
        for file in self.files().into_iter().filter(is_inside) {
            fsx::remove(&file)?;
            let above = file.ancestors().skip(1).take_while(|dir| *dir != place && dir.starts_with(place));
            dirs.extend(above.map(Path::to_path_buf));
        }
        // Python would find an empty directory as well. The deepest ones come first.
        for dir in dirs.iter().rev() {
            fsx::remove(&dir.join("__pycache__"))?;
            // Fails if another package has files there.
            let _ = std::fs::remove_dir(dir);
        }
        fsx::remove(&self.record)
    }
}

/// The packages in an environment.
pub fn packages(venv: &Path) -> Vec<Package> {
    let package = |record: PathBuf| {
        let (name, version) = record.file_name()?.to_str()?.strip_suffix(".dist-info")?.rsplit_once('-')?;
        let time = fsx::meta(&record).ok()?.mtime;
        Some(Package { name: normal(name), version: version.to_owned(), time, record })
    };
    entries(venv).filter_map(package).collect()
}

/// Compiled modules in an environment that were made from files of the checkout `top`. An installer brings them there even if
/// Python takes everything else from the directory of a package. Those in mere copies only count `with_copies`.
pub fn modules_from(top: &Path, venv: &Path, with_copies: bool) -> Vec<PathBuf> {
    if !policy::is_venv(venv) || !leads_into(top, venv) {
        return Vec::new();
    }
    let counts = |package: &Package| package.origin(top).is_some_and(|(_, is_editable)| is_editable || with_copies);
    let files = packages(venv).into_iter().filter(counts).flat_map(|package| package.files());
    files.filter(|file| policy::is_module(file)).collect()
}

/// Names and versions of all packages in a lockfile of uv, Poetry, PDM or Pipenv.
pub fn packages_in(lockfile: &str) -> BTreeSet<(String, String)> {
    let in_toml = lockfile.split("[[package]]").filter_map(|text| {
        let setting = |start| text.lines().find_map(|line| line.strip_prefix(start)?.strip_suffix('"'));
        Some((normal(setting("name = \"")?), setting("version = \"").unwrap_or_default().to_owned()))
    });
    // Pipenv writes JSON. What the file says about itself looks like another group of packages, which does no harm.
    let groups: BTreeMap<String, BTreeMap<String, Value>> = serde_json::from_str(lockfile).unwrap_or_default();
    let in_json = groups.values().flatten().map(|(name, package)| {
        (normal(name), package["version"].as_str().unwrap_or_default().trim_start_matches("==").to_owned())
    });
    in_toml.chain(in_json).collect()
}

/// The names of the packages that a lockfile of uv installs as copies of directories.
pub fn copies_in(lockfile: &str) -> BTreeSet<String> {
    let packages = lockfile.split("[[package]]").filter(|text| text.contains("\nsource = { directory = "));
    packages.flat_map(packages_in).map(|(name, _)| name).collect()
}

/// The directories with the packages of an environment.
pub fn places(venv: &Path) -> impl Iterator<Item = PathBuf> {
    let libraries = [venv.join("lib"), venv.join("lib64"), venv.to_path_buf()];
    let versions = libraries.into_iter().flat_map(|dir| std::fs::read_dir(dir).into_iter().flatten().flatten());
    versions.map(|entry| entry.path().join("site-packages")).filter(|place| fsx::exists(place))
}

/// The program that runs code in an environment.
pub fn interpreter(venv: &Path) -> PathBuf {
    venv.join(if cfg!(windows) { "Scripts/python.exe" } else { "bin/python" })
}

/// All that is in these directories.
fn entries(venv: &Path) -> impl Iterator<Item = PathBuf> {
    places(venv).flat_map(|place| {
        let items = fsx::list(&place).unwrap_or_default();
        items.into_iter().map(move |item| place.join(item.name))
    })
}

/// Whether an environment has packages that were installed from the checkout that `needles` look for.
pub fn has_packages_of(needles: &Needles, venv: &Path) -> bool {
    let record = |entry: PathBuf| match entry.extension()?.to_str()? {
        "pth" => Some(entry),
        "dist-info" => Some(entry.join("direct_url.json")),
        _ => None,
    };
    let mut records = entries(venv).filter_map(record);
    records.any(|record| std::fs::read(record).is_ok_and(|text| needles.occur_in(&text)))
}

/// The name of a package as lockfiles write it.
fn normal(name: &str) -> String {
    let parts: Vec<&str> = name.split(['-', '_', '.']).filter(|part| !part.is_empty()).collect();
    parts.join("-").to_lowercase()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::git::testing::write;

    const PLACE: &str = if cfg!(windows) { "Lib/site-packages" } else { "lib/python3.13/site-packages" };

    #[test]
    fn a_package_goes_with_all_that_it_has_brought_and_leaves_that_of_others() {
        let dir = tempfile::tempdir().unwrap();
        let venv = canonical(dir.path()).unwrap();
        write(&venv.join(PLACE), &[("shop/mail/a.py", ""), ("shop/mail/__pycache__/a.pyc", ""), ("shop/tax.py", "")]);
        write(&venv, &[("tool", ""), ("outside", "")]);
        let up = if cfg!(windows) { "../.." } else { "../../.." };
        let list = format!("\"shop/mail/a.py\",sha256=x,1\n{up}/tool,sha256=x,1\n{up}/../elsewhere,,\n");
        write(&venv.join(PLACE), &[("Shop.Mail-1.0.dist-info/RECORD", &(list + "Shop.Mail-1.0.dist-info/RECORD,,\n"))]);
        let packages = packages(&venv);
        assert_eq!(packages.iter().map(|package| &*package.name).collect::<Vec<_>>(), ["shop-mail"]);
        packages[0].uninstall(&venv).unwrap();
        let left = fsx::list(&venv.join(PLACE).join("shop")).unwrap();
        assert_eq!(left.iter().map(|item| item.name.to_str().unwrap()).collect::<Vec<_>>(), ["tax.py"]);
        assert!(!venv.join("tool").exists() && venv.join("outside").exists() && !packages[0].record.exists());
    }

    #[test]
    fn a_package_behind_a_link_stays() {
        let dir = tempfile::tempdir().unwrap();
        let shared = dir.path().join("shared");
        write(&shared, &[("tax.py", ""), ("tax-1.0.dist-info/RECORD", "tax.py,,\n")]);
        let venv = dir.path().join("env");
        std::fs::create_dir_all(venv.join(PLACE).parent().unwrap()).unwrap();
        fsx::make_dir_link(&shared, &venv.join(PLACE)).unwrap();
        packages(&venv)[0].uninstall(&venv).unwrap();
        assert!(shared.join("tax.py").exists() && shared.join("tax-1.0.dist-info/RECORD").exists());
    }

    #[test]
    fn modules_from_a_checkout_are_found_in_its_own_environment_only() {
        let dir = tempfile::tempdir().unwrap();
        let top = canonical(dir.path()).unwrap().join("shop");
        let url = top.to_string_lossy().replace('\\', "/");
        let origin =
            format!(r#"{{"url": "file:///{}", "dir_info": {{"editable": true}}}}"#, url.trim_start_matches('/'));
        for venv in [top.join(".venv"), top.with_file_name("env")] {
            write(&venv, &[("pyvenv.cfg", "")]);
            let record = "shop-1.0.dist-info/RECORD";
            write(
                &venv.join(PLACE),
                &[(record, "shop/a.py,,\nshop/a.so,,\n"), ("shop-1.0.dist-info/direct_url.json", &origin)],
            );
        }
        fsx::make_dir_link(&top.with_file_name("env"), &top.join("env")).unwrap();
        let found = [".venv", "env"].map(|venv| modules_from(&top, &top.join(venv), false));
        assert_eq!(found, [vec![top.join(".venv").join(PLACE).join("shop/a.so")], vec![]]);
    }

    #[test]
    fn copies_are_told_from_packages_that_are_used_in_their_directories() {
        let dir = tempfile::tempdir().unwrap();
        let top = canonical(dir.path()).unwrap();
        write(&top, &[("my libs/tax/a.py", ""), ("my libs/mail/a.py", "")]);
        let url = format!("file:///{}/my%20libs", top.to_string_lossy().replace('\\', "/").trim_start_matches('/'));
        let record = |name: &str| format!(".venv/{PLACE}/{name}-1.0.dist-info/direct_url.json");
        let of_uv = format!(r#"{{"url": "{url}/tax", "dir_info": {{"editable": false}}}}"#);
        let of_poetry = format!(r#"{{"url": "{url}/tax", "dir_info": {{}}}}"#);
        let editable = format!(r#"{{"url": "{url}/mail", "dir_info": {{"editable": true}}}}"#);
        let elsewhere = r#"{"url": "https://x/six.whl", "archive_info": {}}"#;
        write(&top, &[(&record("a"), &of_uv), (&record("b"), &of_poetry), (&record("c"), &editable)]);
        write(&top, &[(&record("d"), elsewhere)]);
        let mut packages = packages(&top.join(".venv"));
        packages.sort_by(|a, b| a.name.cmp(&b.name));
        let tax = Path::new("my libs/tax").to_path_buf();
        let found: Vec<_> = packages.iter().map(|package| package.copied_from(&top)).collect();
        assert_eq!(found, [Some(tax.clone()), Some(tax), None, None]);
    }

    #[test]
    fn the_packages_in_every_kind_of_lockfile_are_found() {
        let of_uv = "version = 1\n\n[[package]]\nname = \"Ruamel.Yaml\"\nversion = \"1.2\"\nsource = { registry = \"x\" }\n\
                     dependencies = [\n    { name = \"other\" },\n]\n\n\
                     [[package]]\nname = \"tax\"\nsource = { directory = \"libs/tax\" }\n";
        let of_pipenv = r#"{"_meta": {}, "default": {"six": {"version": "==1.0"}}, "develop": {"mail_er": {}}}"#;
        let found = |text| -> Vec<String> {
            packages_in(text).into_iter().map(|(name, version)| format!("{name} {version}")).collect()
        };
        assert_eq!(found(of_uv), ["ruamel-yaml 1.2", "tax "]);
        assert_eq!(found(of_pipenv), ["mail-er ", "six 1.0"]);
        assert_eq!(copies_in(of_uv).into_iter().collect::<Vec<_>>(), ["tax"]);
    }
}
