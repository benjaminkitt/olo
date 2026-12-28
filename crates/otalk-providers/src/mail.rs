//! Read the native Mail cache one mailbox at a time. The host supplies
//! its connection status. Only Mail's native transport can send a draft.

use std::{
    collections::HashMap,
    fs::{self, File},
    io::Write,
    path::{Path, PathBuf},
};

use olo_mail::{
    Account, Folder, Store, Summary,
    book::Book,
    compose::{self, Outgoing},
    store::{Draft, Kept, new_rev},
};
use serde_json::json;
use tempfile::NamedTempFile;

#[cfg(test)]
use crate::recovery::{Cut, interrupt};
use crate::{Approval, Error, Grant, Kind, MAX_BYTES, MAX_ROWS, Principal, Request, Result, Row, id};

pub struct Mailbox {
    store: Store,
    account: Account,
    reach: Option<String>,
    name: String,
    validity: u32,
    grant: Grant,
}

pub struct Mail {
    pub mailbox: Folder,
    pub offline: bool,
    pub partial: bool,
    pub conversations: Vec<Conversation>,
}

pub struct Conversation {
    pub key: String,
    pub subject: String,
    pub messages: Vec<Message>,
}

pub struct Message {
    pub id: String,
    pub summary: Summary,
    pub version: String,
}

impl Mailbox {
    /// Bind to the server's mailbox name and UIDVALIDITY. A new mailbox
    /// with the old name needs a fresh grant.
    pub fn open(approval: Approval, store: Store, account: Account, reach: Option<String>, folder: &Folder) -> Result<Self> {
        if folder.validity == 0 {
            return Err(Error::Unavailable);
        }
        let grant = Grant::new(approval, Kind::Message, false);
        Ok(Self { store, account, reach, name: folder.name.clone(), validity: folder.validity, grant })
    }

    pub fn grant(&self) -> &Grant {
        &self.grant
    }

    pub fn watch(&self, request: &Request, changed: impl Fn() + Send + Sync + 'static) -> Result<()> {
        self.grant.watch(request, vec![self.store.dir(&self.account.id())], move |_| changed())
    }

    pub fn refresh(&self, request: &Request, offline: bool, now: i64) -> Result<Mail> {
        self.grant.clone().refresh(request, || {
            let account = self.account.id();
            let (mailbox, messages) = {
                let _held = self.store.lock_at(&account, self.reach.as_deref()).map_err(|_| Error::Unavailable)?;
                self.grant.check(request)?;
                let folder = self.store.folders(&account).into_iter().find(|f| f.name == self.name).ok_or(Error::Missing)?;
                if folder.validity != self.validity {
                    return Err(Error::Replaced);
                }
                (folder, self.store.summaries(&account, &self.name))
            };
            if messages.len() > MAX_ROWS {
                return Err(Error::Limit);
            }
            let partial = messages.len() != mailbox.exists as usize;
            // Group after selecting the granted mailbox. A reply in another
            // folder must not supply the subject, sender, date or count.
            // Mail can group several copies with the same Message-ID into
            // one letter. Each copy still has its own UID and cached fields.
            let mut by_uid: HashMap<_, _> = messages.iter().map(|s| (s.uid, s.clone())).collect();
            let kept = Kept { account: self.account.clone(), folders: vec![(mailbox.clone(), messages)], reach: self.reach.clone() };
            let book = Book::new(vec![kept], &[], now);
            let mut rows = Vec::new();
            let mut conversations = Vec::new();
            for thread in book.threads {
                self.grant.check(request)?;
                let mut messages = Vec::new();
                for copy in thread.letters.iter().flat_map(|&i| &book.letters[i].copies) {
                    let summary = by_uid.remove(&copy.uid).ok_or(Error::Conflict)?;
                    let key = id((&account, &self.reach, &self.name, self.validity, summary.uid));
                    let date = summary.date.checked_mul(1000).ok_or(Error::Invalid)?;
                    rows.push(Row {
                        id: key.clone(),
                        body: json!({
                            "subject": summary.subject, "date": date, "sender": summary.from.address,
                            "mailbox": mailbox.name, "conversation": thread.key, "read": summary.flags.seen,
                            "offline": offline, "partial": partial,
                        }),
                    });
                    messages.push(Message { id: key, version: id(&summary), summary });
                    request.progress(rows.len());
                }
                conversations.push(Conversation { key: thread.key, subject: thread.subject, messages });
            }
            if !by_uid.is_empty() {
                return Err(Error::Conflict);
            }
            self.grant.publish(request, rows)?;
            Ok(Mail { mailbox, offline, partial, conversations })
        })
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Access {
    Open,
    Save,
    Send,
}

#[derive(Debug, PartialEq, Eq)]
pub enum Delivery {
    Sent,
    Uncertain,
}

/// The pilot accepts plain messages. Mail must handle attachments,
/// forwarded files and drafts already uploaded to a server.
#[derive(Clone)]
pub struct Compose {
    owner: Principal,
    reach: Option<String>,
    original: Draft,
    pub to: String,
    pub subject: String,
    pub text: String,
}

impl Compose {
    fn of(scope: &Drafts, draft: Draft) -> Result<Self> {
        if !draft.attachments.is_empty() || draft.forwards.is_some() || draft.server.is_some() || !draft.left.is_empty() || !draft.cc.is_empty() || !draft.bcc.is_empty() {
            return Err(Error::ReadOnly);
        }
        Ok(Self { owner: scope.grant.0.approval.principal.clone(), reach: scope.reach.clone(), to: draft.to.clone(), subject: draft.subject.clone(), text: draft.text.clone(), original: draft })
    }

    pub fn id(&self) -> &str {
        &self.original.id
    }

    pub fn revision(&self) -> u64 {
        self.original.rev
    }
}

pub struct Drafts {
    grant: Grant,
    store: Store,
    account: Account,
    reach: Option<String>,
    receipts: PathBuf,
    access: Access,
}

impl Drafts {
    /// Keep the receipt directory in the broker's durable state. Every
    /// process sending through this broker must use the same directory.
    pub fn new(approval: Approval, store: Store, account: Account, reach: Option<String>, receipts: &Path, access: Access) -> Self {
        let grant = Grant::new(approval, Kind::Draft, access != Access::Open);
        Self { grant, store, account, reach, receipts: receipts.into(), access }
    }

    pub fn grant(&self) -> &Grant {
        &self.grant
    }

    pub fn open(&self, request: &Request, existing: Option<&str>) -> Result<Compose> {
        self.grant.begin(request)?;
        if self.access != Access::Open {
            return Err(Error::Denied);
        }
        let account = self.account.id();
        let _held = self.store.lock_at(&account, self.reach.as_deref()).map_err(|_| Error::Unavailable)?;
        let draft = match existing {
            Some(key) => self.store.drafts().into_iter().find(|d| d.account == account && d.id == key).ok_or(Error::Missing)?,
            None => Draft { account, id: compose::new_id(&self.account.address), ..Default::default() },
        };
        self.grant.check(request)?;
        Compose::of(self, draft)
    }

    fn receipt(&self, draft: &Compose) -> Result<PathBuf> {
        if draft.original.account != self.account.id() || draft.reach != self.reach || draft.owner != self.grant.0.approval.principal {
            return Err(Error::Denied);
        }
        Ok(self.receipts.join(id((&draft.original.account, draft.id()))))
    }

    pub fn save(&self, request: &Request, draft: &Compose, now: i64) -> Result<Compose> {
        self.grant.writing(request)?;
        if self.access != Access::Save {
            return Err(Error::ReadOnly);
        }
        if draft.to.len() + draft.subject.len() + draft.text.len() > MAX_BYTES || draft.to.contains(['\r', '\n', '\0']) || draft.subject.contains(['\r', '\n', '\0']) {
            return Err(Error::Invalid);
        }
        let receipt = self.receipt(draft)?;
        let _held = self.store.lock_at(&self.account.id(), self.reach.as_deref()).map_err(|_| Error::Unavailable)?;
        let _all = self.store.lock_all()?;
        if receipt.try_exists()? {
            return Err(Error::Conflict);
        }
        let current = self.store.drafts().into_iter().find(|d| d.id == draft.id());
        if current.as_ref() != (draft.revision() != 0).then_some(&draft.original) {
            return Err(Error::Conflict);
        }
        let mut saved = draft.original.clone();
        saved.to.clone_from(&draft.to);
        saved.subject.clone_from(&draft.subject);
        saved.text.clone_from(&draft.text);
        if current.as_ref() == Some(&saved) {
            self.grant.check(request)?;
            return Compose::of(self, saved);
        }
        saved.saved = now;
        saved.rev = new_rev();
        self.grant.check(request)?;
        #[cfg(test)]
        crate::recovery::before_draft_save(&self.store);
        self.store.save_draft(&saved)?;
        #[cfg(test)]
        interrupt(Cut::DraftSaved);
        self.grant.check(request)?;
        Compose::of(self, saved)
    }

    /// Claim the Message-ID durably before handing a saved revision to
    /// Mail. An interrupted attempt leaves a receipt that blocks retries,
    /// even if the broker restarts before receiving the SMTP reply.
    pub fn send(&self, request: &Request, draft: &Compose, transport: impl FnOnce(&Account, &Outgoing) -> std::result::Result<(), String>) -> Result<Delivery> {
        self.grant.writing(request)?;
        if self.access != Access::Send {
            return Err(Error::ReadOnly);
        }
        let saved = &draft.original;
        if saved.rev == 0 || saved.to != draft.to || saved.subject != draft.subject || saved.text != draft.text {
            return Err(Error::Conflict);
        }
        let receipt = self.receipt(draft)?;
        let outgoing = saved.outgoing(&self.account.address);
        if outgoing.recipients().is_empty() {
            return Err(Error::Invalid);
        }
        // One claim per Message-ID, even when another editor saves a
        // newer revision during submission. Only the exact saved draft
        // on the same server can reuse the result.
        let revision = id((&self.reach, saved));
        let pending = format!("pending {revision}");
        let sent = format!("sent {revision}");
        {
            let _held = self.store.lock_at(&saved.account, self.reach.as_deref()).map_err(|_| Error::Unavailable)?;
            let _all = self.store.lock_all()?;
            self.grant.check(request)?;
            if receipt.try_exists()? {
                let prior = fs::read(&receipt)?;
                return if prior == sent.as_bytes() {
                    Ok(Delivery::Sent)
                } else if prior == pending.as_bytes() {
                    Ok(Delivery::Uncertain)
                } else {
                    Err(Error::Conflict)
                };
            }
            if !self.store.drafts().contains(saved) {
                return Err(Error::Conflict);
            }
            fs::create_dir_all(&self.receipts)?;
            File::open(self.receipts.parent().ok_or(Error::Invalid)?)?.sync_all()?;
            #[cfg(test)]
            interrupt(Cut::ReceiptFolder);
            let mut tmp = NamedTempFile::new_in(&self.receipts)?;
            tmp.write_all(pending.as_bytes())?;
            tmp.as_file().sync_all()?;
            #[cfg(test)]
            interrupt(Cut::ClaimStaged);
            self.grant.check(request)?;
            tmp.persist_noclobber(&receipt).map_err(|e| Error::from(e.error))?;
            #[cfg(test)]
            interrupt(Cut::ClaimPublished);
            File::open(&self.receipts)?.sync_all()?;
            #[cfg(test)]
            interrupt(Cut::ClaimSynced);
        }
        self.grant.check(request)?;
        if transport(&self.account, &outgoing).is_err() {
            return Ok(Delivery::Uncertain);
        }
        let complete = || -> std::io::Result<()> {
            let mut tmp = NamedTempFile::new_in(&self.receipts)?;
            tmp.write_all(sent.as_bytes())?;
            tmp.as_file().sync_all()?;
            #[cfg(test)]
            interrupt(Cut::SentStaged);
            tmp.persist(&receipt)?;
            #[cfg(test)]
            interrupt(Cut::SentPublished);
            File::open(&self.receipts)?.sync_all()?;
            #[cfg(test)]
            interrupt(Cut::SentSynced);
            let _all = self.store.lock_all()?;
            if self.store.drafts().contains(saved) {
                self.store.remove_draft(&saved.id)?;
                #[cfg(test)]
                interrupt(Cut::DraftRemoved);
            }
            Ok(())
        };
        complete().map_err(|_| Error::Uncertain)?;
        Ok(Delivery::Sent)
    }
}
