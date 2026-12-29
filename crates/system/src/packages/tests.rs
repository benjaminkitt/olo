use super::*;

#[test]
fn ids() {
    let p = Package { id: "akmod-nvidia;3:580.95-1.fc45;x86_64;rpmfusion-nonfree".into(), installed: false, summary: String::new() };
    assert_eq!((p.name(), p.version()), ("akmod-nvidia", "3:580.95-1.fc45"));
    assert_eq!(status(8), Some("Downloading"));
}

#[derive(Default)]
struct FakePk {
    signals: Vec<zbus::Message>,
    loaded: bool,
    refresh_heals: bool,
    packages: Vec<Package>,
    refreshes: usize,
    installed: Vec<Vec<String>>,
    removed: Vec<Vec<String>>,
    provides: Vec<(String, Package)>,
}

impl FakePk {
    fn reply(&self, method: &str, progress: &mut dyn FnMut(Progress)) -> Result<Reply> {
        if self.signals.is_empty() {
            return Ok(Reply::default());
        }
        transaction_result(method, self.signals.iter().cloned().map(Ok), progress)
    }

    fn pkg(name: &str, installed: bool) -> Package {
        let repo = if installed { "installed:fedora" } else { "fedora" };
        Package { id: format!("{name};1.0-1.fc45;{};{repo}", std::env::consts::ARCH), installed, summary: String::new() }
    }
}

impl Client for FakePk {
    fn resolve(&mut self, filter: u64, names: Vec<String>) -> Result<Vec<Package>> {
        if !self.loaded {
            return Ok(Vec::new());
        }
        let want_installed = filter & FILTER_INSTALLED != 0;
        let want_not_installed = filter & FILTER_NOT_INSTALLED != 0;
        Ok(self.packages.iter().filter(|p| names.iter().any(|n| n == p.name())).filter(|p| (!want_installed || p.installed) && (!want_not_installed || !p.installed)).cloned().collect())
    }

    fn refresh(&mut self, _progress: &mut dyn FnMut(Progress)) -> Result<()> {
        self.refreshes += 1;
        if self.refresh_heals {
            self.loaded = true;
        }
        Ok(())
    }

    fn install_packages(&mut self, ids: &[String], progress: &mut dyn FnMut(Progress)) -> Result<Reply> {
        self.installed.push(ids.to_vec());
        self.reply("InstallPackages", progress)
    }

    fn remove_packages(&mut self, ids: &[String], progress: &mut dyn FnMut(Progress)) -> Result<Reply> {
        self.removed.push(ids.to_vec());
        self.reply("RemovePackages", progress)
    }

    fn get_updates(&mut self) -> Result<Vec<Package>> {
        Ok(Vec::new())
    }

    fn provides_installed(&mut self, names: &[String]) -> Vec<(String, Package)> {
        self.provides.iter().filter(|(n, _)| names.iter().any(|q| q == n)).cloned().collect()
    }
}

fn signal(name: &str, body: &(impl serde::Serialize + DynamicType)) -> zbus::Message {
    zbus::Message::signal(PATH, TRANSACTION, name).unwrap().build(body).unwrap()
}

#[test]
fn packagekit_queries_keep_matches_and_report_progress() {
    let one = FakePk::pkg("one", true);
    let two = FakePk::pkg("two", false);
    let signals = [signal("Package", &(1u32 | (5 << 16), &one.id, "")), signal("Packages", &(vec![(2u32, &two.id, "")],)), signal("Finished", &(1u32, 0u32))];
    let mut progress = Vec::new();
    let reply = transaction_result("Resolve", signals.into_iter().map(Ok), &mut |p| progress.push(p)).unwrap();
    assert_eq!(reply.packages, [one, two]);
    assert_eq!(progress, [Progress::Package("one".into()), Progress::Package("two".into())]);
}

#[test]
fn packagekit_errors_always_explain_what_failed() {
    for (code, details, expected) in [
        (36u32, "", "Package conflict"),
        (35, "  \n", "File conflict"),
        (36, "Transaction failed: ", "Package conflict"),
        (36, "Transaction failed: Transaction failed:  ", "Package conflict"),
        (999, "", "PackageKit error 999"),
        (36, "Transaction failed: one conflicts with two", "one conflicts with two"),
        (36, "one conflicts with two", "one conflicts with two"),
    ] {
        let signals = [signal("ErrorCode", &(code, details)), signal("Finished", &(2u32, 0u32))];
        let error = transaction_result("RemovePackages", signals.into_iter().map(Ok), &mut |_| {}).unwrap_err();
        assert_eq!(error.to_string(), expected);
    }
}

#[test]
fn packagekit_undo_records_only_requested_installs() {
    let mut pk = changes(false, 12);
    let changed = install_with(&mut pk, &["one", "two"], &mut |_| {}).unwrap();
    assert_eq!(pk.installed[0].len(), 2);
    assert_eq!(changed, ["one"]);
}

#[test]
fn packagekit_undo_records_only_requested_removals() {
    let mut pk = changes(true, 13);
    let changed = remove_with(&mut pk, &["one", "two"], &mut |_| {}).unwrap();
    assert_eq!(pk.removed[0].len(), 2);
    assert_eq!(changed, ["one"]);
}

// A second transaction took care of two after Resolve. Only one
// and its dependency changed in this transaction.
fn changes(remove: bool, action: u32) -> FakePk {
    let pkg = |name: &str| FakePk::pkg(name, remove);
    let report = |info: u32, name: &str| signal("Package", &(info, FakePk::pkg(name, !remove).id, ""));
    FakePk {
        loaded: true,
        packages: vec![pkg("one"), pkg("two")],
        signals: vec![report(10, "two"), report(action, "one"), report(action, "dependency"), report(action, "one"), signal("Finished", &(1u32, 0u32))],
        ..Default::default()
    }
}

#[test]
fn packagekit_undo_ignores_changes_to_dependencies_alone() {
    let mut pk = changes(true, 13);
    pk.signals = vec![signal("Package", &(13u32, FakePk::pkg("dependency", true).id, "")), signal("Finished", &(1u32, 0u32))];
    assert!(remove_with(&mut pk, &["one", "two"], &mut |_| {}).unwrap().is_empty());
}

#[test]
fn packagekit_undo_keeps_the_plan_when_no_changes_are_reported() {
    let mut pk = changes(false, 12);
    pk.signals = vec![signal("Finished", &(1u32, 0u32))];
    assert_eq!(install_with(&mut pk, &["one", "two"], &mut |_| {}).unwrap(), ["one", "two"]);
}

#[test]
fn packagekit_undo_leaves_out_an_explicitly_empty_batch() {
    for remove in [false, true] {
        let mut pk = changes(remove, if remove { 13 } else { 12 });
        pk.signals = vec![signal("Packages", &(Vec::<(u32, String, String)>::new(),)), signal("Finished", &(1u32, 0u32))];
        let change = if remove { remove_with::<FakePk> } else { install_with };
        assert_eq!(change(&mut pk, &["one", "two"], &mut |_| {}).unwrap(), Vec::<String>::new());
    }
}

#[test]
fn packagekit_undo_matches_the_package_build_across_repository_changes() {
    let mut pk = changes(true, 13);
    let entries = vec![(13u32 | (5 << 16), FakePk::pkg("two", false).id, ""), (13u32, "one;other;noarch;installed".to_owned(), "")];
    pk.signals = vec![signal("Packages", &(entries,)), signal("Finished", &(1u32, 0u32))];
    assert_eq!(remove_with(&mut pk, &["one", "two"], &mut |_| {}).unwrap(), ["two"]);
}

#[test]
fn packagekit_undo_needs_a_successful_transaction() {
    for last in [signal("Finished", &(2u32, 0u32)), signal("Destroy", &())] {
        let mut pk = changes(true, 13);
        *pk.signals.last_mut().unwrap() = last;
        assert!(remove_with(&mut pk, &["one", "two"], &mut |_| {}).is_err());
    }
}

#[test]
fn empty_sack_is_reported_and_retried_on_install_and_remove() {
    let pkgs = vec![FakePk::pkg("glibc", true), FakePk::pkg("libwayland-server", true)];

    // Wedged daemon that heals when RefreshCache re-runs dnf5_setup_base.
    let mut pk = FakePk { loaded: false, refresh_heals: true, packages: pkgs.clone(), ..Default::default() };
    assert!(matches!(resolve_with(&mut pk, &["libwayland-server"]), Err(ResolveError::EmptySack)));
    assert_eq!(updates_with(&mut pk).unwrap_err().to_string(), EMPTY_SACK_MESSAGE);

    install_with(&mut pk, &["libwayland-server"], &mut |_| {}).expect("refresh reloads sack and sees package is installed");
    assert_eq!(pk.refreshes, 1);
    assert!(pk.installed.is_empty());

    pk.loaded = false;
    remove_with(&mut pk, &["libwayland-server"], &mut |_| {}).expect("refresh reloads sack before removing");
    assert_eq!(pk.refreshes, 2);
    assert_eq!(pk.removed.len(), 1);

    // Wedged daemon that stays unloaded even after RefreshCache.
    let mut stuck = FakePk { loaded: false, refresh_heals: false, packages: pkgs, ..Default::default() };
    assert_eq!(install_with(&mut stuck, &["libwayland-server"], &mut |_| {}).unwrap_err().to_string(), EMPTY_SACK_MESSAGE);
    assert_eq!(remove_with(&mut stuck, &["libwayland-server"], &mut |_| {}).unwrap_err().to_string(), EMPTY_SACK_MESSAGE);
    assert_eq!(stuck.refreshes, 2);
}

#[test]
fn healthy_empty_resolve_stays_empty() {
    let mut pk = FakePk { loaded: true, refresh_heals: false, packages: vec![FakePk::pkg("glibc", true)], ..Default::default() };
    assert_eq!(resolve_with(&mut pk, &["akmod-nvidia"]).unwrap(), Vec::new());
    assert_eq!(updates_with(&mut pk).unwrap(), Vec::new());
    assert_eq!(install_with(&mut pk, &["akmod-nvidia"], &mut |_| {}).unwrap_err().to_string(), "not in any repository: akmod-nvidia");
    remove_with(&mut pk, &["akmod-nvidia"], &mut |_| {}).unwrap();
    assert_eq!(pk.refreshes, 0);
    assert!(pk.removed.is_empty());
}

#[test]
fn installed_under_another_name() {
    let mut pk = FakePk {
        loaded: true,
        refresh_heals: false,
        packages: vec![FakePk::pkg("glibc", true)],
        provides: vec![("mesa-vulkan-drivers".to_owned(), FakePk::pkg("mesa-vulkan-drivers", true))],
        ..Default::default()
    };
    let found = resolve_with(&mut pk, &["mesa-vulkan-drivers"]).expect("answered");
    assert_eq!(found.iter().map(|p| (p.name(), p.installed)).collect::<Vec<_>>(), vec![("mesa-vulkan-drivers", true)]);
    install_with(&mut pk, &["mesa-vulkan-drivers"], &mut |_| {}).expect("already installed under another name");
    assert!(pk.installed.is_empty());
}

/// Steam brings the 32-bit driver. The computer's own is still missing.
#[test]
fn a_32_bit_provider_leaves_the_package_missing() {
    let missing = FakePk::pkg("mesa-vulkan-drivers", false);
    let i686 = Package { id: "mesa-vulkan-drivers;26.3.2-1.fc45;i686;updates".into(), installed: true, summary: String::new() };
    let mut pk =
        FakePk { loaded: true, refresh_heals: false, packages: vec![FakePk::pkg("glibc", true), missing.clone()], provides: vec![("mesa-vulkan-drivers".to_owned(), i686)], ..Default::default() };
    assert_eq!(resolve_with(&mut pk, &["mesa-vulkan-drivers"]).unwrap(), std::slice::from_ref(&missing));
    install_with(&mut pk, &["mesa-vulkan-drivers"], &mut |_| {}).unwrap();
    assert_eq!(pk.installed, [[missing.id]]);
}

/// dnf's daemon has lists of its own, and every package provides its
/// own name: dnf finds gcc while PackageKit's lists aren't loaded.
#[test]
fn an_answer_from_dnf_does_not_hide_an_empty_sack() {
    let missing = FakePk::pkg("kernel-devel-matched", false);
    let mut pk = FakePk {
        loaded: false,
        refresh_heals: true,
        packages: vec![FakePk::pkg("glibc", true), FakePk::pkg("gcc", true), missing.clone()],
        provides: vec![("gcc".to_owned(), FakePk::pkg("gcc", true))],
        ..Default::default()
    };
    let changed = install_with(&mut pk, &["gcc", "kernel-devel-matched"], &mut |_| {}).expect("the lists are loaded again");
    assert_eq!(changed, ["kernel-devel-matched"], "what Undo removes");
    assert_eq!((pk.refreshes, pk.installed), (1, vec![vec![missing.id]]));
}

/// This machine’s package lists.
#[test]
#[ignore]
fn live() {
    eprintln!("{:?}", resolve(&["kernel", "linux-firmware", "akmod-nvidia"]));
    eprintln!("{:?}", updates().map(|u| u.into_iter().map(|p| p.id).collect::<Vec<_>>()));
}

#[test]
fn repeated_query_signals_keep_distinct_candidates_and_each_progress_event() {
    let one = "rex;1.1.0~alpha.3927;amd64;manual:superlogical-snapshot-main";
    let two = "rex;1.1.0~alpha.3930;amd64;superlogical-snapshot-main";
    let other = "rex;1.1.0~alpha.3930;amd64;other";
    for method in ["Resolve", "GetUpdates"] {
        let signals =
            [signal("Package", &(1u32, one, "Rex")), signal("Packages", &(vec![(2u32, two, ""), (1, one, ""), (2, other, ""), (2, one, ""), (2, two, "")],)), signal("Finished", &(1u32, 0u32))];
        let mut progress = Vec::new();
        let result = transaction_result(method, signals.into_iter().map(Ok), &mut |p| progress.push(p)).unwrap();
        let rows: Vec<_> = result.packages.iter().map(|p| (p.id.as_str(), p.installed)).collect();
        assert_eq!(rows, [(one, true), (two, false), (other, false), (one, false)]);
        assert_eq!(result.packages[0].summary, "Rex");
        assert_eq!(progress, vec![Progress::Package("rex".into()); 6]);
    }
}

#[test]
fn native_packages_include_the_debian_and_rpm_names_for_this_machine() {
    for (cpu, debian, foreign) in [("x86_64", "amd64", "arm64"), ("aarch64", "arm64", "amd64")] {
        for arch in [cpu, debian, "noarch", "all"] {
            assert!(native_arch(cpu, arch), "{cpu} should accept {arch}");
        }
        for arch in [foreign, "i386", "armhf", "any", ""] {
            assert!(!native_arch(cpu, arch), "{cpu} should reject {arch}");
        }
    }
    let package = |id: &str| Package { id: id.to_owned(), installed: true, summary: String::new() };
    assert_eq!(native(&package("rex;1.1.0~alpha.3927;amd64;installed")), cfg!(target_arch = "x86_64"));
    assert!(native(&package("rex-archive-keyring;2026.09.18;all;installed")));
    assert!(!native(&package("rex;1.0.1")));
}
