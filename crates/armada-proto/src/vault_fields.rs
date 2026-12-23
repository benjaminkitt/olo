//! What of a Vault item's fields is said in plain text, and what its public keys are called:
//! the same wherever an item is kept, listed or outlined (the Vault, the daemon, the app
//! and `oa`).

use std::collections::{HashMap, HashSet};

use crate::VaultFieldPayload;

/// The username an item with `fields` is listed by: `username`, unless that is one of its
/// secrets. (What the Vault lists an item by is kept unsealed, and shown to all who list it.)
pub fn vault_listed_username(username: Option<String>, fields: &[VaultFieldPayload]) -> Option<String> {
    let username = username.filter(|name| !name.trim().is_empty())?;
    let held = |secret: bool| fields.iter().any(|f| f.secret == secret && f.value.trim() == username.trim());
    (!held(true) || held(false)).then_some(username)
}

/// The key each of an item's `fields` is read by, all of them different. A field is found by its
/// key in any case, so keys that differ only in case are the same. It is the field's own key,
/// but for two:
/// - A private key (`private` says of each field whether it is one) is read as its public key,
///   by `KEY_public`.
/// - A field with the key of one before it gets a number, as `KEY_2`. (An import by an earlier
///   release kept two one-time passwords as `totp` both.)
///
/// A key that is taken gets a number too, and no number makes the name another field is found
/// by ([`FieldKeys`]).
pub fn vault_read_keys(fields: &[VaultFieldPayload], private: &[bool]) -> Vec<String> {
    let mut keys = FieldKeys::of(fields.iter().map(|f| f.key.as_str()), fields.iter().map(|f| f.label.as_str()));
    let public: Vec<Option<String>> = fields.iter().zip(private).map(|(f, private)| private.then(|| keys.take(format!("{}_public", f.key)))).collect();
    fields.iter().zip(public).map(|(field, public)| public.unwrap_or_else(|| keys.own(field.key.clone()))).collect()
}

/// The option that has `oa vault get` read field `key`, for a shell to read, on one line
/// whatever the key holds. A key that starts with `-` is given after `=`: as the next word,
/// `oa` would take it for another of its options. For a key that no command can be given, it
/// is the option that lists the item's fields: `oa` takes a blank one for no value, and an
/// argument ends at a NUL, before which it may be another field's key.
pub fn vault_field_option(key: &str) -> String {
    if key.trim().is_empty() || key.contains('\0') {
        return "--outline".to_owned();
    }
    let word = vault_shell_word(key);
    if key.starts_with('-') { format!("--field={word}") } else { format!("--field {word}") }
}

/// `word` as one shell word, on one line: as it is where it holds only letters, digits and
/// `._/-` (and doesn't start with `-`), else in single quotes, or where it holds a control
/// character or a line's end in `$'…'`, with each byte of those as its number.
pub fn vault_shell_word(word: &str) -> String {
    let breaks = |c: char| c.is_control() || matches!(c, '\u{2028}' | '\u{2029}');
    if !word.is_empty() && !word.starts_with('-') && word.chars().all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '/' | '-')) {
        return word.to_owned();
    }
    if !word.chars().any(breaks) {
        return format!("'{}'", word.replace('\'', r"'\''"));
    }
    let mut said = String::from("$'");
    for c in word.chars() {
        match c {
            '\\' | '\'' => said.extend(['\\', c]),
            c if breaks(c) => said.extend(c.encode_utf8(&mut [0; 4]).bytes().map(|b| format!("\\{b:03o}"))),
            c => said.push(c),
        }
    }
    said + "'"
}

/// The keys of an item's fields as they are given out, each to one field alone, in any case.
pub(crate) struct FieldKeys {
    /// Those given, and those that fields have of their own, given yet or not: a number that
    /// makes one of these would take it from its field.
    used: HashSet<String>,
    /// Those of the fields' own that were given.
    owned: HashSet<String>,
    /// What the item's fields are labelled. A field is found by its label too, where no field
    /// has that for its key: a number that makes one of these would find another in its place.
    labels: HashSet<String>,
    /// The number to try next for each key that was taken. (Those before it are all used, and
    /// an item may keep a great many fields under one key.)
    next: HashMap<String, usize>,
}

impl FieldKeys {
    /// None given yet, of an item whose fields have these keys of their own (some of them the
    /// same) and these labels.
    pub(crate) fn of(keys: impl IntoIterator<Item = impl AsRef<str>>, labels: impl IntoIterator<Item = impl AsRef<str>>) -> Self {
        fn folded(names: impl IntoIterator<Item = impl AsRef<str>>) -> HashSet<String> {
            names.into_iter().map(|name| name.as_ref().to_ascii_lowercase()).collect()
        }
        Self { used: folded(keys), owned: HashSet::new(), labels: folded(labels), next: HashMap::new() }
    }

    /// The key of the next field that has `key` of its own: that for the first, and one with a
    /// number for each after it.
    pub(crate) fn own(&mut self, key: String) -> String {
        if self.owned.insert(key.to_ascii_lowercase()) { key } else { self.take(key) }
    }

    /// `key` where no field has it yet, else the first of `key_2`, `key_3`… that is free: no
    /// field's key or label. For an empty one it is `field`, where that is free.
    pub(crate) fn take(&mut self, key: String) -> String {
        let made_up = key.is_empty();
        let base = if made_up { "field".to_owned() } else { key };
        let folded = base.to_ascii_lowercase();
        if !(made_up && self.labels.contains(&folded)) && self.used.insert(folded.clone()) {
            return base;
        }
        let next = self.next.entry(folded.clone()).or_insert(2);
        loop {
            #[cfg(test)]
            tests::TRIED.set(tests::TRIED.get() + 1);
            let n = *next;
            *next += 1;
            let key = format!("{folded}_{n}");
            if !self.labels.contains(&key) && self.used.insert(key) {
                return format!("{base}_{n}");
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    thread_local! {
        /// How many numbers were tried for keys on this thread.
        pub(super) static TRIED: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
    }

    /// `keys` as an item's fields are read by them.
    fn told_apart(keys: Vec<String>) -> Vec<String> {
        let fields: Vec<_> = keys.into_iter().map(|key| VaultFieldPayload { key, label: "one-time password".into(), value: String::new(), secret: true, section: None, kind: None }).collect();
        vault_read_keys(&fields, &vec![false; fields.len()])
    }

    /// The fields of an item that keeps a great many under one key are told apart in about a
    /// try for each. (Fault: each tried every number from 2 again, for each read of the item
    /// and with the whole Vault waiting for it.)
    #[test]
    fn many_fields_kept_under_one_key_are_told_apart_in_a_try_each() {
        const FIELDS: usize = 1_000;
        let kept = (0..FIELDS).map(|n| if n % 2 == 0 { "totp".to_owned() } else { "TOTP".to_owned() }).chain((2..FIELDS).step_by(3).map(|n| format!("totp_{n}"))).collect();
        let keys = told_apart(kept);
        assert_eq!(keys.iter().map(|key| key.to_ascii_lowercase()).collect::<HashSet<_>>().len(), keys.len(), "two fields have one key");
        assert!(TRIED.get() <= 2 * keys.len(), "{} numbers tried for {} fields", TRIED.get(), keys.len());
    }
}
