use anyhow::{anyhow, bail, Context, Result};
use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::path::{Path, PathBuf};

pub mod modprobe;

/// Where a module source's files are in the recovery: the vendor_boot
/// ramdisk's modules under /lib/modules, the vendor_dlkm and vendor
/// partitions where they are mounted, and the kernel's own modules in
/// system_dlkm, where they can be under flatten/ or straight in lib/.
pub fn source_dirs(sources: &[String]) -> Result<Vec<PathBuf>> {
    let mut dirs = Vec::new();
    for source in sources {
        let paths: &[&str] = match source.as_str() {
            "vendor_boot" => &["/lib/modules"],
            "vendor_dlkm" => &["/vendor_dlkm/lib/modules"],
            "vendor" => &["/vendor/lib/modules"],
            "system_dlkm" => &["/system_dlkm/flatten/lib/modules", "/system_dlkm/lib/modules"],
            _ => bail!("unknown module source {source:?}"),
        };
        dirs.extend(paths.iter().map(PathBuf::from));
    }
    Ok(dirs)
}

/// Load `names` (module names without `.ko`) with their dependencies. Each
/// comes from the first of `dirs` that holds it. Dependencies stay with
/// their module's tree until a file is absent, then use the first tree that
/// holds it and follow that tree's modules.dep. A module the kernel already
/// has counts as loaded. Each requested root is inserted with its
/// dependencies before the next root is resolved.
pub fn load(dirs: &[PathBuf], names: &[String]) -> Result<Vec<PathBuf>> {
    load_with(dirs, names, |path| insmod(path, ""))
}

fn load_with(
    dirs: &[PathBuf],
    names: &[String],
    mut insert: impl FnMut(&Path) -> Result<()>,
) -> Result<Vec<PathBuf>> {
    let mut resolver = Resolver { dirs, graphs: BTreeMap::new(), seen: BTreeSet::new(), order: Vec::new() };
    for name in names {
        let file = format!("{name}.ko");
        let (source, path) = resolver.locate(&file).ok_or_else(|| anyhow!("{file} is in none of {dirs:?}"))?;
        let first_new = resolver.order.len();
        resolver.visit(source, &file, path)?;
        for path in &resolver.order[first_new..] {
            insert(path)?;
        }
    }
    Ok(resolver.order)
}

struct Resolver<'a> {
    dirs: &'a [PathBuf],
    graphs: BTreeMap<usize, ModuleGraph>,
    seen: BTreeSet<PathBuf>,
    order: Vec<PathBuf>,
}

impl Resolver<'_> {
    fn locate(&self, file: &str) -> Option<(usize, PathBuf)> {
        self.dirs.iter().enumerate().find_map(|(i, dir)| find_file(dir, file).map(|path| (i, path)))
    }

    fn visit(&mut self, source: usize, file: &str, path: PathBuf) -> Result<()> {
        if !self.seen.insert(path.clone()) {
            return Ok(());
        }
        let dir = &self.dirs[source];
        if let std::collections::btree_map::Entry::Vacant(entry) = self.graphs.entry(source) {
            entry.insert(parse_dep(dir)?);
        }
        let deps = self.graphs[&source].deps.get(file).cloned().unwrap_or_default();
        for dep in deps {
            // Duplicate files can have different dependency rows. Stay in this tree until a file is absent.
            let (next, path) = self.graphs[&source].resolve_path(&dep).map(|p| (source, p))
                .or_else(|| self.locate(&dep))
                .ok_or_else(|| anyhow!("{dep}, needed by {file} in {}, is in none of {:?}", dir.display(), self.dirs))?;
            self.visit(next, &dep, path)?;
        }
        self.order.push(path);
        Ok(())
    }
}

/// A `modules.dep` graph: each module file mapped to the module files it
/// depends on. Keys and values are reduced to bare file names so the graph is
/// independent of where the modules were sourced from (GKI devices keep them
/// in several places: vendor_boot ramdisk, vendor_dlkm, vendor).
#[derive(Debug, Default)]
pub struct ModuleGraph {
    pub base: PathBuf,
    pub deps: BTreeMap<String, Vec<String>>,
}

pub fn parse_dep(base: impl AsRef<Path>) -> Result<ModuleGraph> {
    let base = base.as_ref().to_path_buf();
    let dep_path = base.join("modules.dep");
    let text = fs::read_to_string(&dep_path)
        .with_context(|| format!("read {}", dep_path.display()))?;
    let mut deps = BTreeMap::new();
    for line in text.lines() {
        let line = line.trim();
        if line.is_empty() {
            continue;
        }
        let Some((lhs, rhs)) = line.split_once(':') else {
            continue;
        };
        let name = basename(lhs.trim());
        let ds = rhs.split_whitespace().map(basename).collect();
        deps.insert(name, ds);
    }
    Ok(ModuleGraph { base, deps })
}

fn basename(p: &str) -> String {
    Path::new(p)
        .file_name()
        .map(|s| s.to_string_lossy().into_owned())
        .unwrap_or_else(|| p.to_string())
}

impl ModuleGraph {
    /// Topologically ordered load list. With an empty `requested`, every module
    /// in the graph is scheduled; otherwise only the requested modules and
    /// their transitive dependencies, dependencies first.
    pub fn load_order(&self, requested: &[String]) -> Vec<String> {
        let mut order = Vec::new();
        let mut seen = BTreeSet::new();
        let list: Vec<String> = if requested.is_empty() {
            self.deps.keys().cloned().collect()
        } else {
            requested.to_vec()
        };
        for m in list {
            self.visit(&m, &mut seen, &mut order);
        }
        order
    }

    fn visit(&self, m: &str, seen: &mut BTreeSet<String>, order: &mut Vec<String>) {
        if !seen.insert(m.to_string()) {
            return;
        }
        if let Some(ds) = self.deps.get(m) {
            for d in ds {
                self.visit(d, seen, order);
            }
        }
        order.push(m.to_string());
    }

    pub fn resolve_path(&self, module: &str) -> Option<PathBuf> {
        find_file(&self.base, module)
    }
}

fn find_file(dir: &Path, name: &str) -> Option<PathBuf> {
    let direct = dir.join(name);
    if direct.is_file() {
        return Some(direct);
    }
    for entry in fs::read_dir(dir).ok()?.flatten() {
        if !entry.file_type().is_ok_and(|t| t.is_dir()) {
            continue;
        }
        let child = entry.path();
        // A nested tree with its own depfile belongs to a different kernel or page size.
        if !child.join("modules.dep").is_file() && let Some(path) = find_file(&child, name) {
            return Some(path);
        }
    }
    None
}

/// Hand the open module `file` to the kernel with the settings `params`.
#[cfg(target_os = "android")]
fn finit_module(file: &fs::File, params: &str) -> std::io::Result<()> {
    use std::os::unix::io::AsRawFd;
    let params = std::ffi::CString::new(params).map_err(|e| std::io::Error::new(std::io::ErrorKind::InvalidInput, e))?;
    let rc = unsafe { libc::syscall(libc::SYS_finit_module, file.as_raw_fd(), params.as_ptr(), 0 as libc::c_int) };
    if rc != 0 {
        return Err(std::io::Error::last_os_error());
    }
    Ok(())
}

#[cfg(not(target_os = "android"))]
fn finit_module(_file: &fs::File, _params: &str) -> std::io::Result<()> {
    Err(std::io::Error::new(std::io::ErrorKind::Unsupported, "modules are loaded only on the phone"))
}

pub fn insmod(path: impl AsRef<Path>, params: &str) -> Result<()> {
    let path = path.as_ref();
    let f = fs::File::open(path).with_context(|| format!("open {}", path.display()))?;
    match finit_module(&f, params) {
        Ok(()) => Ok(()),
        // Already loaded is success for our purposes.
        Err(e) if e.raw_os_error() == Some(libc::EEXIST) => Ok(()),
        Err(e) => Err(e).with_context(|| format!("finit_module {}", path.display())),
    }
}

/// Take `names` out of the kernel, last loaded first. A module the kernel
/// does not have is not an error.
pub fn unload(names: &[String]) -> Result<Vec<String>> {
    let mut gone = Vec::new();
    for name in names.iter().rev() {
        if removed(name)? {
            gone.push(name.clone());
        }
    }
    Ok(gone)
}

#[cfg(target_os = "android")]
fn removed(name: &str) -> Result<bool> {
    let cname = std::ffi::CString::new(name).map_err(|e| anyhow!("{name} is no module's name: {e}"))?;
    let rc = unsafe { libc::syscall(libc::SYS_delete_module, cname.as_ptr(), libc::O_NONBLOCK as libc::c_int) };
    if rc == 0 {
        return Ok(true);
    }
    let e = std::io::Error::last_os_error();
    if e.raw_os_error() == Some(libc::ENOENT) {
        return Ok(false);
    }
    Err(anyhow!("{name} is still in the kernel: {e}"))
}

#[cfg(not(target_os = "android"))]
fn removed(_name: &str) -> Result<bool> {
    bail!("modules are loaded only on the phone")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn orders_dependencies_first() {
        let mut deps = BTreeMap::new();
        deps.insert("a.ko".to_string(), vec!["b.ko".to_string()]);
        deps.insert("b.ko".to_string(), vec!["c.ko".to_string()]);
        deps.insert("c.ko".to_string(), vec![]);
        let g = ModuleGraph { base: PathBuf::new(), deps };
        let order = g.load_order(&["a.ko".to_string()]);
        assert_eq!(order, vec!["c.ko", "b.ko", "a.ko"]);
    }

    fn resolve(dirs: &[PathBuf], names: &[String]) -> Result<Vec<PathBuf>> {
        load_with(dirs, names, |_| Ok(()))
    }

    fn source(root: &Path, dir: &str, table: &str, files: &[&str]) -> PathBuf {
        let dir = root.join(dir);
        fs::create_dir_all(&dir).unwrap();
        fs::write(dir.join("modules.dep"), table).unwrap();
        for file in files {
            fs::write(dir.join(file), []).unwrap();
        }
        dir
    }

    #[test]
    fn inserts_resolved_roots_once_before_a_later_root_fails() {
        let tmp = tempfile::tempdir().unwrap();
        let vendor = source(tmp.path(), "vendor", "radio.ko: shared.ko\nwifi.ko: shared.ko", &["radio.ko", "wifi.ko"]);
        let system = source(tmp.path(), "system", "shared.ko:", &["shared.ko"]);
        let dirs = [vendor.clone(), system.clone()];
        let names = ["radio".into(), "wifi".into(), "missing".into()];
        let mut inserted = Vec::new();
        let error = load_with(&dirs, &names, |path| {
            inserted.push(path.to_path_buf());
            Ok(())
        }).unwrap_err();

        assert!(error.to_string().contains("missing.ko"), "{error}");
        assert_eq!(inserted, [system.join("shared.ko"), vendor.join("radio.ko"), vendor.join("wifi.ko")]);
    }

    #[test]
    fn dependencies_stay_with_the_requesting_source_until_the_file_is_missing() {
        let tmp = tempfile::tempdir().unwrap();
        let boot = source(tmp.path(), "boot", "cfg80211.ko:\n", &["cfg80211.ko"]);
        let vendor = source(tmp.path(), "vendor", concat!(
            "/vendor/lib/modules/fig.ko: /vendor/lib/modules/cfg80211.ko /system/lib/modules/rfkill.ko\n",
            "/vendor/lib/modules/cfg80211.ko: /system/lib/modules/rfkill.ko\n",
            "/system/lib/modules/rfkill.ko:\n",
        ), &["fig.ko", "cfg80211.ko"]);
        let system = source(tmp.path(), "system", "rfkill.ko: helper.ko\nhelper.ko:\n", &["rfkill.ko", "helper.ko"]);
        let dirs = [boot.clone(), vendor.clone(), system.clone()];
        assert_eq!(resolve(&dirs, &["fig".into()]).unwrap(), [
            system.join("helper.ko"), system.join("rfkill.ko"), vendor.join("cfg80211.ko"), vendor.join("fig.ko"),
        ]);
        assert_eq!(resolve(&dirs, &["cfg80211".into()]).unwrap(), [boot.join("cfg80211.ko")]);
    }

    #[test]
    fn fallback_finds_nested_files_but_does_not_cross_into_another_kernel_tree() {
        let tmp = tempfile::tempdir().unwrap();
        let boot = source(tmp.path(), "boot", "", &[]);
        source(&boot, "16K", "helper.ko:", &["helper.ko"]);
        let vendor = source(tmp.path(), "vendor", "radio.ko: helper.ko", &["radio.ko"]);
        let system = source(tmp.path(), "system", "kernel/net/helper.ko: leaf.ko", &["leaf.ko"]);
        fs::create_dir_all(system.join("kernel/net")).unwrap();
        fs::write(system.join("kernel/net/helper.ko"), []).unwrap();
        assert_eq!(resolve(&[boot, vendor.clone(), system.clone()], &["radio".into()]).unwrap(), [
            system.join("leaf.ko"), system.join("kernel/net/helper.ko"), vendor.join("radio.ko"),
        ]);
    }

    #[test]
    fn system_dlkm_layouts_keep_the_configured_source_priority() {
        let dirs = source_dirs(&["vendor_boot".into(), "system_dlkm".into(), "vendor".into()]).unwrap();
        let tmp = tempfile::tempdir().unwrap();
        let dirs: Vec<_> = dirs.iter().map(|d| tmp.path().join(d.strip_prefix("/").unwrap())).collect();
        let legacy = source(tmp.path(), "system_dlkm/flatten/lib/modules", "radio.ko:", &["radio.ko"]);
        source(tmp.path(), "vendor/lib/modules", "radio.ko:", &["radio.ko"]);
        assert_eq!(resolve(&dirs, &["radio".into()]).unwrap(), [legacy.join("radio.ko")]);
        fs::remove_dir_all(legacy).unwrap();
        let stock = source(tmp.path(), "system_dlkm/lib/modules", "radio.ko:", &["radio.ko"]);
        assert_eq!(resolve(&dirs, &["radio".into()]).unwrap(), [stock.join("radio.ko")]);
    }

    #[test]
    fn an_unused_source_does_not_need_a_readable_dependency_table() {
        let tmp = tempfile::tempdir().unwrap();
        let unused = tmp.path().join("unused");
        fs::create_dir_all(unused.join("modules.dep")).unwrap();
        let used = source(tmp.path(), "used", "radio.ko:", &["radio.ko"]);
        assert_eq!(resolve(&[unused, used.clone()], &["radio".into()]).unwrap(), [used.join("radio.ko")]);
    }

    #[test]
    fn strips_paths_to_basenames() {
        assert_eq!(basename("kernel/drivers/foo/bar.ko"), "bar.ko");
    }
}
