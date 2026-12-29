//! Match a PackageKit update to the repository already checked on disk.
use olo_rex_client::manage::upgrade::{self, Channel, Installation};
use olo_system::packages::Package;

pub(super) fn target(method: Installation, channel: Channel, arch: &str, installed: &str, package: &Package) -> Option<String> {
    let mut fields = package.id.split(';');
    let (name, version, cpu, repo) = (fields.next()?, fields.next()?, fields.next()?, fields.next()?);
    if package.installed || name != "rex" || cpu != arch || fields.next().is_some() {
        return None;
    }
    // APT identifies an origin by publisher, suite and component. Match all
    // three. A similarly named suite or a package from another channel fails.
    let apt = method == Installation::Apt && repo.strip_prefix("superlogical-").and_then(|v| v.strip_suffix("-main")) == Some(channel.name());
    if !apt && !matches!(repo, "rex" | "Rex" | "pkgs.superlogical.com") {
        return None;
    }
    upgrade::package_update(method, channel, installed, version)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_apt_origin_must_match_the_configured_suite_and_component() {
        let check = |repo: &str, installed: bool, channel| {
            let package = Package { id: format!("rex;1.1.0~alpha.3930;amd64;{repo}"), installed, summary: String::new() };
            target(Installation::Apt, channel, "amd64", "1.1.0-snapshot.3927", &package)
        };
        let origin = "superlogical-snapshot-main";
        assert_eq!(check(origin, false, Channel::Snapshot).as_deref(), Some("1.1.0-snapshot.3930"));
        assert!(check(origin, true, Channel::Snapshot).is_none());
        assert!(check(origin, false, Channel::Preview).is_none());
        for other in ["superlogical-preview-main", "superlogical-snapshot-extra", "another-snapshot-main", "superlogical-snapshot-main;other"] {
            assert!(check(other, false, Channel::Snapshot).is_none(), "{other}");
        }
    }
}
