//! Copy Reference for the Vault: one line that names an item, or one of its fields,
//! websites or attachments, for a person to paste to an agent. It says what the thing is
//! and gives the `oa` command that reads it. It never holds a secret's value: an item's
//! command lists its fields with `--outline`, which reads no secret, and an attachment's
//! saves it to a file rather than printing it. It is laid out as an agent's reference is
//! (`agent_reference`), in English, for an agent to read.

use olo_armada_proto::{VaultItemSummary, VaultKeyUse, vault_field_option, vault_shell_word as shell_word};

/// What of a Vault item a reference names.
pub(crate) enum VaultTarget<'a> {
    /// The item. An SSH key is named as one, with the command that shows its public key.
    Item,
    /// A field, by its key and its label: the item's own, or Olo's in English.
    Field {
        key: &'a str,
        label: &'a str,
    },
    /// A website the item keeps as a field (`key`), or the item's own address alone (none).
    Website {
        key: Option<&'a str>,
        url: &'a str,
    },
    File {
        id: &'a str,
        name: &'a str,
        size: u64,
        section: Option<&'a str>,
    },
}

/// The field an SSH key's public key is read by.
#[derive(Clone, Copy)]
pub(crate) struct PublicKey<'a> {
    pub(crate) key: &'a str,
    /// Agents can sign with the key: a public key can be made from its private key.
    pub(crate) signs: bool,
}

/// Whether the project's agents can use `item` now: shared, and for a while only, with that
/// time not over.
pub(crate) fn shared(item: &VaultItemSummary) -> bool {
    item.share.allows(olo_kit::when::now() * 1000)
}

/// The reference to `target` of `item`, in project `project` on `host` (none: this computer).
/// `public` is an SSH key's public key, where it is known.
pub(crate) fn vault_reference(item: &VaultItemSummary, target: VaultTarget, project: &str, host: Option<&str>, public: Option<PublicKey>) -> String {
    let host = host.map(|label| format!(", host “{}”", one_line(label))).unwrap_or_default();
    // (A timed share not over yet says nothing here: it may be by the time the line is read.)
    let shared = shared(item);
    let unshared = if shared { "" } else { ", not shared with agents" };
    let about = format!("(project “{}”, {}, ID {}{host}{unshared})", one_line(project), category_name(&item.category), one_line(&item.item_id));
    let of = format!("of Vault item “{}” {about}", one_line(&item.title));
    let get = format!("oa vault get {} {}", shell_word(&item.tree_id), shell_word(&item.item_id));
    match target {
        VaultTarget::Item if matches!(item.key_use, Some(VaultKeyUse::Signing(_))) => {
            format!("SSH key “{}” in the Vault {about}. Only release signing uses it. oa vault public {} {}", one_line(&item.title), shell_word(&item.tree_id), shell_word(&item.item_id))
        }
        VaultTarget::Item if let Some(public) = public.filter(|_| crate::vault_tab::is_ssh_key(item)) => {
            let says = if item.key_use == Some(VaultKeyUse::Inactive) || !shared || !public.signs { "" } else { " Agents sign through SSH with it." };
            format!("SSH key “{}” in the Vault {about}.{says} {get} {}", one_line(&item.title), vault_field_option(public.key))
        }
        VaultTarget::Item => format!("Vault item “{}” {about}. {get} --outline", one_line(&item.title)),
        VaultTarget::Field { key, label } => format!("Field “{}” {of}. {get} {}", one_line(label), vault_field_option(key)),
        VaultTarget::Website { key: Some(key), url } => format!("Website {} {of}. {get} {}", one_line(url), vault_field_option(key)),
        VaultTarget::Website { key: None, url } => format!("Website {} {of}. {get} --outline", one_line(url)),
        VaultTarget::File { id, name, size, section } => {
            let size = one_line(&olo_armada_proto::files::size_said(size));
            let section = section.map(|section| format!(" in section “{}”", one_line(section))).unwrap_or_default();
            format!("Attachment “{}” ({size}){section} {of}. {get} --file {} --out {}", one_line(name), shell_word(id), shell_word(&out_name(name)))
        }
    }
}

/// A 1Password category's name as a person reads it ("SSH_KEY" → "SSH Key"), in English,
/// where Olo knows the category.
pub(crate) fn category_word(category: &str) -> Option<&'static str> {
    Some(match category.to_ascii_uppercase().replace([' ', '-'], "_").as_str() {
        "LOGIN" => "Login",
        "PASSWORD" => "Password",
        "SECURE_NOTE" => "Secure Note",
        "SSH_KEY" | "SSHKEY" => "SSH Key",
        "API_CREDENTIAL" => "API Credential",
        "CREDIT_CARD" => "Credit Card",
        "CRYPTO_WALLET" => "Crypto Wallet",
        "IDENTITY" => "Identity",
        "DOCUMENT" => "Document",
        "BANK_ACCOUNT" => "Bank Account",
        "DATABASE" => "Database",
        "DRIVER_LICENSE" => "Driver License",
        "EMAIL_ACCOUNT" => "Email Account",
        "MEDICAL_RECORD" => "Medical Record",
        "MEMBERSHIP" => "Membership",
        "OUTDOOR_LICENSE" => "Outdoor License",
        "PASSPORT" => "Passport",
        "REWARD_PROGRAM" => "Reward Program",
        "WIRELESS_ROUTER" => "Wireless Router",
        "SERVER" => "Server",
        "SOCIAL_SECURITY_NUMBER" => "Social Security Number",
        "SOFTWARE_LICENSE" => "Software License",
        _ => return None,
    })
}

/// [`category_word`], or for a category Olo doesn't know, its own words with their first
/// letters capitals.
pub(crate) fn category_name(category: &str) -> String {
    if let Some(word) = category_word(category) {
        return word.to_owned();
    }
    let words = one_line(&category.replace('_', " ").to_lowercase());
    let named: Vec<String> = words
        .split(' ')
        .filter(|w| !w.is_empty())
        .map(|w| {
            let mut letters = w.chars();
            letters.next().map(|first| first.to_uppercase().chain(letters).collect()).unwrap_or_default()
        })
        .collect();
    if named.is_empty() { "Item".to_owned() } else { named.join(" ") }
}

/// `text` on one line: its runs of white space one space, and no control character.
pub(crate) fn one_line(text: &str) -> String {
    text.split_whitespace().collect::<Vec<_>>().join(" ").chars().filter(|c| !c.is_control()).collect()
}

/// The file name an attachment is saved under: its name with no folder in it, or
/// `attachment` where nothing is left. One that starts with `-` is given in its folder
/// (`./--json`), so that `oa` doesn't take it for an option.
fn out_name(name: &str) -> String {
    let name = one_line(name).replace('/', "_");
    let name = match name.trim_start_matches('.') {
        "" => "attachment",
        name => name,
    };
    // (A file's name has 255 bytes at most, an attachment's 255 characters.)
    let name = olo_armada_proto::files::numbered(name, 1);
    if name.starts_with('-') { format!("./{name}") } else { name }
}

#[cfg(test)]
mod tests {
    use super::*;
    use olo_armada_proto::VaultShare;

    fn item(category: &str, share: VaultShare, key_use: Option<VaultKeyUse>) -> VaultItemSummary {
        VaultItemSummary {
            item_id: "vi-3k2j9q".into(),
            tree_id: "web site".into(),
            title: "Stripe\nstaging".into(),
            category: category.into(),
            url: None,
            username: None,
            source_op_ref: None,
            field_keys: vec!["private_key".into()],
            created_by: "Dana".into(),
            created_at: 1,
            updated_at: 1,
            added_by_agent: false,
            share,
            tags: Vec::new(),
            key_use,
            ask_before_signing: None,
        }
    }

    /// What a person pastes to an agent: one line, the label's own newline and control
    /// characters gone, every argument one shell word whatever its name holds, no value of
    /// the item's, and a command that exists for what it names. (Faults: a label's newline
    /// or `$(…)` ran as a second command in the agent's shell; an item's reference printed
    /// every secret into the agent's context; an attachment's bytes went to its terminal; an
    /// SSH key's command named a subcommand `oa` doesn't have; an unshared item's
    /// reference sent an agent to a refusal without saying why; and `oa` took a field named
    /// `--region` for an option.)
    #[test]
    fn a_reference_is_one_line_with_safe_arguments_and_no_value() {
        let login = item("LOGIN", VaultShare::On, None);
        let field = VaultTarget::Field { key: "api key$(rm -rf ~)", label: "API key\u{1b}[2J" };
        assert_eq!(
            vault_reference(&login, field, "Website", Some("build-1"), None),
            "Field “API key[2J” of Vault item “Stripe staging” (project “Website”, Login, ID vi-3k2j9q, host “build-1”). \
             oa vault get 'web site' vi-3k2j9q --field 'api key$(rm -rf ~)'"
        );
        let file = VaultTarget::File { id: "vf-1", name: "../id_rsa\n", size: 2100, section: Some("Keys\nold") };
        assert_eq!(
            vault_reference(&login, file, "Website", None, None),
            "Attachment “../id_rsa” (3 KB) in section “Keys old” of Vault item “Stripe staging” (project “Website”, Login, ID vi-3k2j9q). oa vault get 'web site' vi-3k2j9q --file vf-1 --out _id_rsa"
        );
        // (Its `--out` was taken for `oa`'s own option, and the file went to the terminal.)
        let option = VaultTarget::File { id: "vf-2", name: "--json", size: 1, section: None };
        assert!(vault_reference(&login, option, "Website", None, None).ends_with(" --file vf-2 --out ./--json"));
        // (255 characters, which the Vault takes, are more bytes than a file's name may have:
        // the command failed with “File name too long”.)
        let long = format!("{}.pem", "鍵".repeat(251));
        let line = vault_reference(&login, VaultTarget::File { id: "vf-3", name: &long, size: 1, section: None }, "Website", None, None);
        let out = line.rsplit(" --out ").next().unwrap().trim_matches('\'');
        assert!(out.len() <= 255 && out.starts_with('鍵') && out.ends_with(".pem"), "{} bytes: {out}", out.len());
        // (A key a store or an older import gave: an option's name, or more than one line.)
        let field = |key| vault_reference(&login, VaultTarget::Field { key, label: "Region" }, "Website", None, None);
        assert!(field("--region").ends_with(" vi-3k2j9q --field='--region'"), "{}", field("--region"));
        assert!(field("a\nb").ends_with(" vi-3k2j9q --field $'a\\012b'"), "{}", field("a\nb"));
        let website = VaultTarget::Website { key: Some("--json"), url: "https://example.com" };
        assert!(vault_reference(&login, website, "Website", None, None).ends_with(" vi-3k2j9q --field='--json'"));
        let unshared = item("API_CREDENTIAL", VaultShare::Off, None);
        assert_eq!(
            vault_reference(&unshared, VaultTarget::Item, "Website", None, None),
            "Vault item “Stripe staging” (project “Website”, API Credential, ID vi-3k2j9q, not shared with agents). oa vault get 'web site' vi-3k2j9q --outline"
        );
        let website = VaultTarget::Website { key: Some("website_2"), url: "https://example.com/a b" };
        assert!(vault_reference(&login, website, "Website", None, None).ends_with(". oa vault get 'web site' vi-3k2j9q --field website_2"));
        let key = item("SSH_KEY", VaultShare::Until(i64::MAX), Some(VaultKeyUse::Ssh));
        let made = |key| Some(PublicKey { key, signs: true });
        assert_eq!(
            vault_reference(&key, VaultTarget::Item, "Website", None, made("private_key_public")),
            "SSH key “Stripe staging” in the Vault (project “Website”, SSH Key, ID vi-3k2j9q). Agents sign through SSH with it. oa vault get 'web site' vi-3k2j9q --field private_key_public"
        );
        assert!(vault_reference(&key, VaultTarget::Item, "Website", None, made("--deploy_public")).ends_with(" vi-3k2j9q --field='--deploy_public'"));
        for (share, key_use) in [(VaultShare::Off, VaultKeyUse::Ssh), (VaultShare::Until(1), VaultKeyUse::Ssh)] {
            assert_eq!(
                vault_reference(&item("SSH_KEY", share, Some(key_use)), VaultTarget::Item, "Website", None, made("private_key_public")),
                "SSH key “Stripe staging” in the Vault (project “Website”, SSH Key, ID vi-3k2j9q, not shared with agents). oa vault get 'web site' vi-3k2j9q --field private_key_public",
                "{share:?}"
            );
        }
        let release = item("SSH_KEY", VaultShare::On, Some(VaultKeyUse::Signing(olo_armada_proto::VaultReleaseRole::Ed25519)));
        assert!(vault_reference(&release, VaultTarget::Item, "Website", None, None).ends_with("Only release signing uses it. oa vault public 'web site' vi-3k2j9q"));
        assert_eq!(category_name("custom_thing"), "Custom Thing");
    }
}
