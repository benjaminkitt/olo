//! Resolve callers against the exact offers they compiled against. Receipt
//! metadata lets us recheck consumers at commit without compiling any apps
//! under the registry lock.

use super::*;

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct Consumer {
    pub id: String,
    pub minimum: u32,
    pub enabled: bool,
    pub offers: BTreeSet<String>,
}

impl Registry {
    pub fn consumers(&self, id: &str) -> Result<Vec<Consumer>> {
        let provider = self.status(id)?;
        let mut users = Vec::new();
        for receipt in self.list()? {
            if let Some(&minimum) = receipt.dependencies.get(id) {
                let offers = receipt.imports.get(&provider.source_name).cloned().unwrap_or_default();
                users.push(Consumer { id: receipt.id, minimum, offers, enabled: receipt.enabled });
            }
        }
        Ok(users)
    }

    pub fn can_remove(&self, id: &str) -> Result<()> {
        let users = self.consumers(id)?;
        let names = users.into_iter().map(|user| user.id).collect::<Vec<_>>();
        ensure!(names.is_empty(), "Update or remove these apps before removing {id}. {}", names.join(", "));
        Ok(())
    }

    pub fn can_disable(&self, id: &str) -> Result<()> {
        let names = self.consumers(id)?.into_iter().filter(|u| u.enabled).map(|u| u.id).collect::<Vec<_>>();
        ensure!(names.is_empty(), "Disable these apps before disabling {id}. {}", names.join(", "));
        Ok(())
    }

    pub(super) fn check_consumers(&self, previous: &Receipt, next: &Receipt) -> Result<()> {
        if previous.version <= next.version && previous.source_name == next.source_name && previous.offers.iter().all(|(name, sig)| next.offers.get(name) == Some(sig)) {
            return Ok(());
        }
        let mut problems = Vec::new();
        for user in self.consumers(&previous.id)? {
            if user.minimum > next.version {
                problems.push(format!("{} needs {} version {} or later", user.id, previous.id, user.minimum));
            }
            for operation in &user.offers {
                if previous.source_name != next.source_name || previous.offers.get(operation) != next.offers.get(operation) {
                    problems.push(format!("{} needs {}.{operation}", user.id, previous.source_name));
                }
            }
        }
        ensure!(problems.is_empty(), "{}. Update the callers or keep the existing offers.", problems.join(". "));
        Ok(())
    }

    pub(super) fn check_imports(&self, receipt: &Receipt, revision: &Revision) -> Result<()> {
        if receipt.imports.is_empty() {
            return Ok(());
        }
        let mut providers = BTreeMap::new();
        for id in receipt.dependencies.keys() {
            let peer = self.status(id)?;
            ensure!(providers.insert(peer.source_name.clone(), peer).is_none(), "Two dependencies have the same source name.");
        }
        for (name, operations) in &revision.imports {
            let provider = providers.get(name).with_context(|| format!("Declare the package providing {name} as a dependency."))?;
            for (operation, sig) in operations {
                ensure!(provider.offers.get(operation) == Some(sig), "{name}.{operation} changed. Rebuild this app against the installed provider.");
            }
        }
        Ok(())
    }
}
