//! A caller depends on the operation and the values it exchanges. A change
//! to a private helper or a function's position in bytecode keeps that contract.

use crate::access::Access;
use crate::check::{Need, Offer};
use crate::types::{Field, Type, Types};
use crate::{Interface, Program};
use std::collections::BTreeMap;

#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize)]
pub struct OfferChange {
    pub app: String,
    pub name: String,
    pub before: String,
    /// None if the app no longer publishes this operation.
    pub after: Option<String>,
}

impl Interface {
    /// Published contracts keyed by the source name used in a caller's grant.
    /// Use the checked interface, or call validate() on data from another process.
    pub fn offer_signatures(&self) -> BTreeMap<String, String> {
        self.offers.iter().map(|offer| (offer.name.to_string(), offer.signature(&self.types))).collect()
    }

    /// Adding an operation keeps every existing grant valid. Changing the app
    /// name retires every grant attached to its previous name.
    pub fn breaking_changes(&self, candidate: &Interface) -> Vec<OfferChange> {
        let mut current = if self.app == candidate.app { candidate.offer_signatures() } else { BTreeMap::new() };
        self.offer_signatures()
            .into_iter()
            .filter_map(|(name, before)| {
                let after = current.remove(&name);
                (after.as_ref() != Some(&before)).then(|| OfferChange { app: self.app.to_string(), name, before, after })
            })
            .collect()
    }
}

pub(crate) type Imports = BTreeMap<String, BTreeMap<String, String>>;

pub(crate) fn imports(needs: &[Need], others: &[Interface]) -> Imports {
    let mut map = Imports::new();
    for need in needs {
        if let Access::App(app, name) = &need.access
            && let Some(provider) = others.iter().find(|p| p.app == *app)
            && let Some(offer) = provider.offers.iter().find(|o| o.name == *name)
        {
            map.entry(app.to_string()).or_default().insert(name.to_string(), offer.signature(&provider.types));
        }
    }
    map
}

impl Program {
    /// Compare these signatures with the installed provider at activation.
    /// The caller may have qualified names or renumbered type indices.
    pub fn import_signatures(&self) -> BTreeMap<String, BTreeMap<String, String>> {
        self.imports.clone()
    }

    /// Only report changes to operations the caller imports.
    pub fn affected_by(&self, changes: &[OfferChange]) -> Vec<OfferChange> {
        changes.iter().filter(|change| self.imports.get(&change.app).is_some_and(|ops| ops.contains_key(&change.name))).cloned().collect()
    }
}

impl Offer {
    /// Print each reachable record or enum once, even for recursive types or
    /// several fields that use the same nested record. Type indices are local.
    pub(crate) fn signature<'a>(&'a self, types: &'a Types) -> String {
        let mut pending = vec![&self.result];
        let params = self
            .params
            .iter()
            .map(|(n, ty)| {
                pending.push(ty);
                format!("{n}: {}", types.show(ty))
            })
            .collect::<Vec<_>>()
            .join(", ");
        let kind = if self.acts { "action" } else { "fn" };
        let mut text = format!("{kind} {}({params}) -> {}", self.name, types.show(&self.result));
        let mut shapes = BTreeMap::new();
        let fields = |fields: &'a [Field], pending: &mut Vec<&'a Type>| {
            fields
                .iter()
                .map(|f| {
                    pending.push(&f.ty);
                    format!("{}: {}", f.name, types.show(&f.ty))
                })
                .collect::<Vec<_>>()
                .join(", ")
        };
        while let Some(ty) = pending.pop() {
            match ty {
                Type::List(t) | Type::Option(t) => pending.push(t),
                Type::Map(k, v) => {
                    pending.push(k);
                    pending.push(v);
                }
                Type::Record(id) => {
                    let r = &types.records[*id as usize];
                    let kind = if r.shared { "kind" } else { "record" };
                    shapes.entry(format!("{kind} {}", r.name)).or_insert_with(|| fields(&r.fields, &mut pending));
                }
                Type::Enum(id) => {
                    let e = &types.enums[*id as usize];
                    shapes.entry(format!("enum {}", e.name)).or_insert_with(|| e.cases.iter().map(|(name, args)| format!("{name}({})", fields(args, &mut pending))).collect::<Vec<_>>().join(", "));
                }
                // Id<Kind> carries the name and key. It transmits no record fields.
                _ => {}
            }
        }
        for (name, shape) in shapes {
            text.push_str(&format!(" {name} {{ {shape} }}"));
        }
        text
    }
}

#[cfg(test)]
mod tests {
    use crate::{Compiler, Inputs, Interface, compile};

    #[test]
    fn direct_dependencies_keep_input_order_without_transitive_providers() {
        let interface = |app: &str, others: &[Interface]| compile(Inputs { app, others, ..Default::default() }).unwrap().interface();
        let hours = interface(r#"app Hours { offer fn minutes() -> Int "Total time" { 45 } view {} }"#, &[]);
        let billing = interface(
            r#"app Billing {
                needs Hours.minutes because "Calculate the fee"
                offer fn fee() -> Int "Fee in cents" { (Hours.minutes() ?? 0) * 100 }
                view {}
            }"#,
            &[hours],
        );
        let addresses = interface("app Addresses { view {} }", &[]);
        let app = r#"app Summary {
            needs Billing.fee because "Show the fee"
            view { Text("{Billing.fee() ?? 0}") }
        }"#;
        let providers = [billing, addresses];
        let inputs = Inputs { app, others: &providers, ..Default::default() };
        let program = compile(inputs).unwrap();
        let cached = Compiler::default().compile(inputs).unwrap();
        assert_eq!(program.dependencies, cached.dependencies);
        assert_eq!(program.dependencies.iter().map(|s| &**s).collect::<Vec<_>>(), ["Billing", "Addresses"]);
        assert_eq!(program.import_signatures().len(), 1);
    }
}
