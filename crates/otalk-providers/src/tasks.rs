//! A To-Do grant pins each selected list. A UID identifies a task across
//! those lists. Only a title or notes edit has a writable inverse here.

use std::{
    collections::{BTreeMap, HashSet},
    io::{Read, Write},
    path::{Path, PathBuf},
};

use jiff::Timestamp;
use olo_todo::{
    item::{self, Remind, Status, ToDo},
    store::{List, hue_of},
};
use serde::{Deserialize, Serialize};
use serde_json::json;
use tempfile::NamedTempFile;

#[cfg(test)]
use crate::recovery::{Cut, interrupt};
use crate::{
    Approval, Error, Grant, Kind, MAX_BYTES, MAX_ROWS, Request, Result, Row,
    calendar::local,
    files::{Directory, Node, held},
    id,
};

#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TaskLink {
    root: Node,
    list: String,
    file: PathBuf,
    uid: String,
}

impl TaskLink {
    pub fn id(&self) -> String {
        id((self.root, &self.uid))
    }
}

#[derive(Clone)]
pub struct Task {
    link: TaskLink,
    data: ToDo,
    version: String,
}

impl Task {
    pub fn link(&self) -> &TaskLink {
        &self.link
    }

    pub fn list(&self) -> &str {
        &self.link.list
    }

    pub fn data(&self) -> &ToDo {
        &self.data
    }

    pub fn version(&self) -> &str {
        &self.version
    }

    fn row(&self) -> Row {
        let data = &self.data;
        let status = match data.status {
            Status::Open => "open",
            Status::Doing => "doing",
            Status::Done => "done",
            Status::Cancelled => "cancelled",
        };
        let reminder = match &data.remind {
            Some(Remind::At(moment)) => local(moment),
            Some(Remind::Before(seconds)) => format!("before {seconds}"),
            None => String::new(),
        };
        let attachments: Vec<_> = data.attachments.iter().map(|a| &a.name).collect();
        Row {
            id: self.link.id(),
            body: json!({
                "title": data.title, "list": self.list(), "section": data.section.as_deref().unwrap_or(""), "order": data.order,
                "notes": data.notes, "status": status, "due": data.due.as_ref().map(local).unwrap_or_default(),
                "reminder": reminder, "attachments": attachments,
            }),
        }
    }
}

#[derive(Default)]
pub struct Edit {
    pub title: Option<String>,
    pub notes: Option<String>,
}

pub struct Tasks {
    root: Directory,
    lists: BTreeMap<String, Directory>,
    grant: Grant,
}

fn text(dir: &Directory, name: &Path) -> Result<String> {
    let mut buf = String::new();
    dir.file(name)?.take(MAX_BYTES as u64 + 1).read_to_string(&mut buf)?;
    if buf.len() > MAX_BYTES {
        return Err(Error::Limit);
    }
    Ok(buf)
}

fn list(dir: &Directory, name: &str) -> Result<List> {
    let metadata = |name: &str| match text(dir, Path::new(name)) {
        Err(Error::Missing) => Ok(String::new()),
        other => other,
    };
    let display = metadata("displayname")?;
    let sections = metadata("olo-sections")?.lines().map(str::trim).filter(|s| !s.is_empty()).map(String::from).collect();
    Ok(List {
        id: name.into(),
        name: if display.trim().is_empty() { name.into() } else { display.trim().into() },
        hue: hue_of(&metadata("color")?).or_else(|| hue_of("#007AFF")).ok_or(Error::Invalid)?,
        sections,
    })
}

impl Tasks {
    pub fn open(approval: Approval, root: &Path, names: &[&str], edit: bool) -> Result<Self> {
        let root = Directory::open(root)?;
        let lists = names.iter().map(|name| Ok((name.to_string(), root.child(name)?))).collect::<Result<_>>()?;
        Ok(Self { root, lists, grant: Grant::new(approval, Kind::Task, edit) })
    }

    pub fn grant(&self) -> &Grant {
        &self.grant
    }

    pub fn watch(&self, request: &Request, changed: impl Fn() + Send + Sync + 'static) -> Result<()> {
        let paths = self.lists.values().map(|l| l.path.clone()).collect();
        self.grant.watch(request, paths, move |_| changed())
    }

    pub fn lists(&self, request: &Request) -> Result<Vec<List>> {
        self.grant.begin(request)?;
        self.root.verify()?;
        let mut lists = Vec::new();
        for (name, dir) in &self.lists {
            self.grant.check(request)?;
            dir.verify()?;
            lists.push(list(dir, name)?);
        }
        self.grant.check(request)?;
        Ok(lists)
    }

    fn scan(&self, request: &Request) -> Result<Vec<Task>> {
        self.root.verify()?;
        let mut tasks = Vec::new();
        let mut seen = HashSet::new();
        let mut bytes = 0;
        for (list, dir) in &self.lists {
            dir.verify()?;
            for entry in dir.entries()? {
                self.grant.check(request)?;
                let entry = entry?;
                let file = PathBuf::from(entry.file_name());
                if !entry.file_type()?.is_file() || !file.to_str().is_some_and(|s| !s.starts_with('.') && s.ends_with(".ics")) {
                    continue;
                }
                let raw = text(dir, &file)?;
                bytes += raw.len();
                if tasks.len() >= MAX_ROWS || bytes > MAX_BYTES {
                    return Err(Error::Limit);
                }
                let Some((data, _)) = item::read_file(&raw) else { continue };
                if data.uid.is_empty() || !seen.insert(data.uid.clone()) {
                    return Err(Error::Conflict);
                }
                let link = TaskLink { root: self.root.node, list: list.clone(), file, uid: data.uid.clone() };
                tasks.push(Task { link, data, version: id(&raw) });
                request.progress(tasks.len());
            }
        }
        self.grant.check(request)?;
        Ok(tasks)
    }

    pub fn refresh(&self, request: &Request) -> Result<Vec<Task>> {
        self.grant.clone().refresh(request, || {
            let mut tasks = self.scan(request)?;
            tasks.sort_by(|a, b| (a.list(), a.data.order, &a.data.uid).cmp(&(b.list(), b.data.order, &b.data.uid)));
            let rows = tasks.iter().map(Task::row).collect();
            self.grant.publish(request, rows)?;
            Ok(tasks)
        })
    }

    fn current(&self, request: &Request, link: &TaskLink) -> Result<Task> {
        if link.root != self.root.node || !self.lists.contains_key(&link.list) {
            return Err(Error::Denied);
        }
        let mut replaced = false;
        for task in self.scan(request)? {
            if task.data.uid == link.uid {
                return Ok(task);
            }
            replaced |= task.link.file == link.file && task.link.list == link.list;
        }
        Err(if replaced { Error::Replaced } else { Error::Missing })
    }

    /// A moved task keeps its ID. Compare its link with the project's
    /// link before accepting its new location.
    pub fn resolve(&self, request: &Request, link: &TaskLink) -> Result<Task> {
        self.grant.begin(request)?;
        self.current(request, link)
    }

    pub fn edit(&self, request: &Request, base: &Task, edit: Edit, now: Timestamp) -> Result<Task> {
        self.grant.writing(request)?;
        if (edit.title.is_some() && !self.grant.allows("title")) || (edit.notes.is_some() && !self.grant.allows("notes")) {
            return Err(Error::Denied);
        }
        let dir = self.lists.get(base.list()).ok_or(Error::Denied)?;
        let lock = std::fs::File::open(held(&dir.fd))?;
        lock.try_lock().map_err(|_| Error::Conflict)?;
        let mut current = self.current(request, &base.link)?;
        if current.link != base.link {
            return Err(Error::Moved);
        }
        let mut changed = current.data.clone();
        let merge = |value: Option<String>, old: &str, current: &mut String| -> Result<()> {
            if let Some(value) = value {
                if value.len() > MAX_BYTES || value.contains(['\0', '\r']) {
                    return Err(Error::Invalid);
                }
                if current != old && *current != value {
                    return Err(Error::Conflict);
                }
                *current = value;
            }
            Ok(())
        };
        merge(edit.title, &base.data.title, &mut changed.title)?;
        merge(edit.notes, &base.data.notes, &mut changed.notes)?;
        if changed == current.data {
            return Ok(current);
        }
        let path = &current.link.file;
        let raw = text(dir, path)?;
        if id(&raw) != current.version {
            return Err(Error::Conflict);
        }
        let updated = item::rewrite(&raw, &current.data, &changed, now).ok_or(Error::Invalid)?;
        if updated.len() > MAX_BYTES {
            return Err(Error::Limit);
        }
        let (saved, _) = item::read_file(&updated).ok_or(Error::Invalid)?;
        changed.modified = saved.modified;
        changed.created = saved.created;
        if changed != saved {
            return Err(Error::Invalid);
        }
        current.version = id(&updated);
        current.data = saved;
        let snapshot = self.grant.access(|s| s.current.rows.clone())?;
        let key = current.link.id();
        let next = if let Some(i) = snapshot.iter().position(|r| r.id == key) {
            let mut rows = snapshot.as_ref().clone();
            rows[i] = current.row();
            Some(self.grant.prepare(rows)?)
        } else {
            None
        };
        let mut tmp = NamedTempFile::new_in(held(&dir.fd))?;
        tmp.write_all(updated.as_bytes())?;
        #[cfg(test)]
        interrupt(Cut::TaskWritten);
        tmp.as_file().sync_all()?;
        #[cfg(test)]
        interrupt(Cut::TaskSynced);
        dir.verify()?;
        if text(dir, path)? != raw {
            return Err(Error::Conflict);
        }
        self.grant.check(request)?;
        tmp.persist(held(&dir.fd).join(path)).map_err(|e| Error::from(e.error))?;
        #[cfg(test)]
        interrupt(Cut::TaskRenamed);
        dir.fd.sync_all().map_err(|_| {
            self.grant.invalidate();
            Error::Uncertain
        })?;
        #[cfg(test)]
        interrupt(Cut::ListSynced);
        drop(lock);
        if let Some(next) = next {
            self.grant.replace(next)?;
        }
        self.grant.check(request)?;
        Ok(current)
    }
}
