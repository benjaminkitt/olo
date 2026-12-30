use super::*;
use base64::{Engine as _, engine::general_purpose::STANDARD};
use serde::{Deserialize, Serialize};

#[path = "promised.rs"]
mod promised;
pub(crate) use promised::DragFolder;

type Cell = (u16, u16);
pub(crate) struct DragItems(Vec<Item>);

#[derive(Clone, Debug, Deserialize, Serialize)]
struct Item {
    kind: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    name: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    data: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    mime: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    size: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    path: Option<String>,
    #[serde(default, rename = "ref", skip_serializing)]
    reference: Option<String>,
}

impl Item {
    fn validate(&self) -> Result<(), String> {
        if !matches!(self.kind.as_str(), "file" | "directory" | "data")
            || !(leaf(&self.name) || self.kind == "data" && self.name.is_empty())
            || self.path.as_ref().is_some_and(|p| !p.starts_with('/') || !clean(p))
            || self.mime.as_ref().is_some_and(|m| !clean(m))
        {
            return Err("The source returned an invalid file.".into());
        }
        Ok(())
    }
}

fn items(payload: &Value) -> Result<Vec<Item>, String> {
    let values = payload.get("items").or_else(|| payload.get("selected")).unwrap_or(payload);
    let list: Vec<Item> = if values.is_array() { serde_json::from_value(values.clone()).map_err(message)? } else { vec![serde_json::from_value(values.clone()).map_err(message)?] };
    if !(1..=MAX_ITEMS).contains(&list.len()) {
        return Err("Choose between 1 and 4,096 files.".into());
    }
    list.iter().try_for_each(Item::validate)?;
    Ok(list)
}

impl Pane {
    pub(crate) fn can_drag(&self) -> bool {
        self.ctrl.api_revision() >= 49 && self.supports("drag")
    }

    pub(crate) fn can_drop(&self) -> bool {
        self.ctrl.api_revision() >= 49 && self.supports("drop")
    }

    pub(crate) fn accepts(&self, kind: &str) -> bool {
        self.can_drop() && self.info.drop.iter().any(|pattern| accepts(pattern, kind))
    }

    pub(crate) async fn drop_text(&self, text: String, cell: Cell) -> Result<(), String> {
        if text.len() > 65536 || !self.accepts("text/plain") {
            return Err("This pane can’t accept that text.".into());
        }
        let item =
            Item { kind: "data".into(), name: "Text.txt".into(), mime: Some("text/plain".into()), size: Some(text.len() as u64), path: None, data: Some(STANDARD.encode(text)), reference: None };
        self.transfer(self.offer(vec![item], Some(cell), None, Vec::new())).await
    }

    async fn call(&self, method: &str, args: Option<Value>) -> Result<Value, String> {
        self.require(method)?;
        let name = format!("{}.{method}", self.info.creator_name);
        let response = self.ctrl.call_block(&name, &self.key.session_id, &self.key.block_id, args).await.map_err(message)?;
        self.check()?;
        Ok(response.payload)
    }

    pub(crate) async fn preview_selected(&self) -> Result<(), String> {
        if self.info.flavor != "com.superlogical.fs.browser" || !self.supports("selected") {
            return Err("Choose a file in a browser or terminal.".into());
        }
        let result = self.call("selected", None).await?;
        let selection = items(&result)?;
        let index = result.get("index").map_or(Some(0), Value::as_u64).ok_or("Invalid selection index.")? as usize;
        if index >= selection.len() {
            return Err("The preview index is outside the selection.".into());
        }
        let mut targets = Vec::new();
        let mut stages = Vec::new();
        for item in &selection {
            let path = item.path.as_deref().ok_or("Choose a file on this host.")?;
            if self.local {
                targets.push(PathBuf::from(path));
            } else {
                if item.kind != "file" {
                    if selection.len() == 1 && item.kind == "directory" {
                        return self.tracker(path).await;
                    }
                    return Err("Choose regular files to preview.".into());
                }
                let stage = tokio::task::spawn_blocking(preview::Stage::preview).await.map_err(message)?.map_err(message)?;
                self.download_tree(path.to_owned(), false, stage.0.clone()).await?;
                targets.push(stage.0.join(path.rsplit('/').next().ok_or("Invalid file name.")?));
                stages.push(stage);
            }
        }
        self.launch_previews(targets, index).await?;
        for mut stage in stages {
            stage.0.clear();
        }
        Ok(())
    }

    pub(crate) fn can_open_selected(&self) -> bool {
        self.ctrl.supports("session.open_items") && self.supports("selected") && self.ctrl.capabilities().creators().is_none_or(|c| opener(&c, None, 1).is_some())
    }

    pub(crate) async fn open_selected(&self) -> Result<(), String> {
        if !self.can_open_selected() {
            return Err("This pane can’t open a selection.".into());
        }
        let selected = self.call("selected", None).await?;
        let mut open = Vec::new();
        for item in items(&selected)? {
            open.push(olo_rex_client::OpenItem {
                kind: item.kind,
                name: item.name,
                path: item.path.ok_or("The selected item has no path.")?,
                host_id: (!self.info.host_id.is_empty()).then(|| self.info.host_id.clone()),
                mime: item.mime,
                size: item.size,
            });
        }
        let index = selected.get("index").map_or(Some(0), Value::as_u64).ok_or("Invalid selection index.")? as usize;
        let first = open.get(index).ok_or("Invalid selection index.")?;
        if let Some(catalog) = self.ctrl.capabilities().creators() {
            let mime = first.mime.as_deref();
            if opener(&catalog, mime, open.len()).is_none() {
                return Err("No available viewer can open this selection.".into());
            }
        }
        // The server inspects the selected file and has the final choice of
        // handler. Other paths may have changed since the browser listed them.
        self.check()?;
        self.ctrl.session_open_items(&self.key.session_id, &self.key.block_id, &open, index).await.map_err(message)?;
        Ok(())
    }

    pub(crate) async fn drop_files(&self, paths: Vec<PathBuf>, at: Option<Cell>) -> Result<(), String> {
        if !(1..=MAX_ITEMS).contains(&paths.len()) {
            return Err("Choose between 1 and 4,096 files.".into());
        }
        let mut selection = Vec::with_capacity(paths.len());
        let mut offered = Vec::with_capacity(paths.len());
        for path in paths {
            let md = tokio::fs::symlink_metadata(&path).await.map_err(message)?;
            if !md.is_file() && !md.is_dir() {
                return Err("Choose a regular file or folder.".into());
            }
            selection.push(Item {
                name: path.file_name().and_then(|s| s.to_str()).ok_or("Invalid file name.")?.into(),
                kind: if md.is_dir() { "directory" } else { "file" }.into(),
                size: md.is_file().then_some(md.len()),
                mime: None,
                reference: None,
                data: None,
                path: if self.local { path.to_str().map(str::to_owned) } else { None },
            });
            offered.push(archive::DroppedPath::new(path, &md));
        }
        self.transfer(Box::pin(self.offer(selection, at, None, offered))).await
    }

    pub(crate) async fn begin_drag(&self, at: Cell) -> Result<DragItems, String> {
        let response = self.call("drag", Some(json!({"at":{"x":at.0,"y":at.1}}))).await?;
        items(&response).map(DragItems)
    }

    pub(crate) async fn receive_drag(&self, source: Pane, items: oneshot::Receiver<Result<DragItems, String>>, confirmed: oneshot::Receiver<()>, until: Instant, at: Cell) -> Result<(), String> {
        const EXPIRED: &str = "This drag has expired. Drag the files again.";
        // Receiving a type and token does not establish that the
        // compositor finished the copy. The offer can still be cancelled.
        let incoming = async {
            confirmed.await.map_err(|_| TRANSFER_CANCELLED)?;
            items.await.map_err(|_| "The source pane is no longer available.")?
        };
        let drag = tokio::select! {
            _ = source.ctrl.disconnected() => return Err(CHANGED.into()),
            _ = self.ctrl.disconnected() => return Err(CHANGED.into()),
            result = tokio::time::timeout_at(until.into(), incoming) => result.map_err(|_| EXPIRED)??,
        };
        if Instant::now() >= until {
            return Err(EXPIRED.into());
        }
        self.drop_from(source, drag, at).await
    }

    pub(crate) async fn drop_from(&self, source: Pane, drag: DragItems, at: Cell) -> Result<(), String> {
        if !source.can_drag() || !self.can_drop() || self.key == source.key {
            return Err("Choose another pane that accepts these files.".into());
        }
        // An offer may carry two live streams and an archive reader.
        // Keep that future out of both panes’ cancellation frames.
        let offer = Box::pin(self.offer(drag.0, Some(at), Some(source.clone()), Vec::new()));
        self.transfer(source.watch_transfer(offer)).await
    }

    async fn offer(&self, selection: Vec<Item>, at: Option<Cell>, source: Option<Pane>, paths: Vec<archive::DroppedPath>) -> Result<(), String> {
        let same = source.as_ref().map_or(self.local, |p| p.ctrl.same_connection(&self.ctrl) && p.info.host_id == self.info.host_id && p.info.host == self.info.host);
        if !(1..=MAX_ITEMS).contains(&selection.len()) || !self.can_drop() {
            return Err("This pane can’t accept these files.".into());
        }
        if self.is_terminal() {
            self.input_program().await?;
        }
        let mut offer = selection.clone();
        let mut remaining = 65536;
        for item in &mut offer {
            item.validate()?;
            if let Some(data) = &item.data {
                let len = inline(data, remaining)?.len();
                remaining -= len;
                if item.size.is_some_and(|n| n != len as u64) {
                    return Err("The source sent the wrong amount of data.".into());
                }
            }
            if !self.accepts(&item.kind) && !item.mime.as_deref().is_some_and(|mime| self.accepts(mime)) {
                return Err("The destination doesn’t accept this type of file.".into());
            }
            if !same {
                item.path = None;
            }
            if item.path.is_none() && item.data.is_none() && (self.ctrl.api_revision() < 51 || source.as_ref().is_some_and(|s| s.ctrl.api_revision() < 51 || item.reference.is_none())) {
                return Err("This server can only accept files on its own host.".into());
            }
        }
        let mut args = json!({"items":offer});
        if let Some((x, y)) = at {
            args["at"] = json!({"x":x,"y":y});
        }
        self.require("drop")?;
        self.permit.begin()?;
        if self.is_terminal() {
            self.before_input();
        }
        let answer = self.call("drop", Some(args)).await?;
        if !answer.is_object() && !answer.is_null() {
            return Err("The destination returned an invalid drop response.".into());
        }
        if let Some(send) = answer.get("send")
            && !send.is_null()
            && !send.as_array().is_some_and(Vec::is_empty)
        {
            return self.send_items(send, selection, source, paths).await;
        }
        Ok(())
    }

    async fn connect_ref(&self, reference: &str) -> Result<archive::Stream, String> {
        self.check()?;
        let reply = self.ctrl.data_connect(&self.key.session_id, &self.key.block_id, reference, olo_rex_client::DATA_BYTES_SUBPROTOCOL).await.map_err(message)?;
        self.check()?;
        olo_rex_client::open_bytes_stream(&self.endpoint, &reply.payload.ticket).await.map_err(message)
    }

    async fn send_items(&self, send: &Value, selection: Vec<Item>, source: Option<Pane>, paths: Vec<archive::DroppedPath>) -> Result<(), String> {
        if self.ctrl.api_revision() < 51 {
            return Err("This server can’t receive file contents.".into());
        }
        let requested = requests(send, &selection, source.is_some())?;
        for (index, target_ref) in requested {
            let item = &selection[index];
            let mut target = self.connect_ref(&target_ref).await?;
            if let Some(source) = &source {
                let mut stream = source.connect_ref(item.reference.as_deref().ok_or("The source file has no stream.")?).await?;
                let expected = archive::Expected { name: &item.name, directory: item.kind == "directory", entries: None, size: if item.kind == "file" { item.size } else { None } };
                archive::receive(self, source, &mut stream, expected, None, Some(&mut target)).await?;
                source.check()?;
            } else if let Some(data) = &item.data {
                archive::send_data(&mut target, &item.name, &inline(data, 65536)?).await?;
            } else {
                let tree = paths.get(index).ok_or("Missing source file.")?.collect().await?;
                if item.size.is_some_and(|n| n != tree.count.size) {
                    return Err("The selected file changed.".into());
                }
                tree.send(self, &mut target).await?;
            }
            if self.is_terminal() {
                self.input_program().await?;
            }
            self.check()?;
            if self.is_terminal() {
                self.before_input();
            }
            target.finish_write().await.map_err(message)?;
            target.finish_transfer().await.map_err(message)?;
        }
        Ok(())
    }
}

fn inline(data: &str, limit: usize) -> Result<Vec<u8>, String> {
    if data.len() <= limit.div_ceil(3) * 4
        && let Ok(bytes) = STANDARD.decode(data)
        && bytes.len() <= limit
    {
        return Ok(bytes);
    }
    Err("Invalid inline drop data.".into())
}

fn accepts(pattern: &str, kind: &str) -> bool {
    pattern == kind || kind.split_once('/').is_some_and(|(major, _)| pattern == "*/*" || pattern.strip_suffix("/*") == Some(major))
}

fn opener<'a>(catalog: &'a olo_rex_client::BlockCreatorList, mime: Option<&str>, count: usize) -> Option<&'a str> {
    catalog
        .creators
        .iter()
        .filter(|creator| creator.availability.as_ref().is_none_or(|a| a.is_ready()))
        .flat_map(|creator| &creator.flavors)
        .filter(|flavor| flavor.ui.iter().any(|s| s == "terminal"))
        .flat_map(|flavor| flavor.open.iter().map(move |claim| (flavor.flavor.as_str(), claim)))
        .filter(|(_, claim)| count == 1 || claim.many)
        .filter(|(_, claim)| claim.types.iter().any(|ty| mime.is_none_or(|kind| accepts(ty, kind))))
        .min_by_key(|(_, claim)| claim.rank == "fallback")
        .map(|(flavor, _)| flavor)
}

fn requests(send: &Value, selection: &[Item], remote: bool) -> Result<Vec<(usize, String)>, String> {
    const INVALID: &str = "The pane requested an invalid set of files.";
    let requested = send.as_array().filter(|a| a.len() <= selection.len()).ok_or(INVALID)?;
    let mut indices = HashSet::new();
    let mut targets = HashSet::new();
    let mut refs = HashSet::new();
    let mut result = Vec::with_capacity(requested.len());
    for entry in requested {
        let i = entry["item"].as_u64().and_then(|v| usize::try_from(v).ok()).ok_or(INVALID)?;
        let item = selection.get(i).ok_or(INVALID)?;
        let target = entry["ref"].as_str().filter(|s| s.starts_with("drop:") && s.len() > 5 && clean(s)).ok_or(INVALID)?;
        if !indices.insert(i) || !targets.insert(target) {
            return Err(INVALID.into());
        }
        if remote {
            let reference = item.reference.as_deref().filter(|s| s.starts_with("drag:") && s.len() > 5 && clean(s)).ok_or(INVALID)?;
            if !refs.insert(reference) {
                return Err(INVALID.into());
            }
        }
        result.push((i, target.into()));
    }
    Ok(result)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn multi_item_open_requires_a_claim_and_prefers_non_fallback_viewers() {
        let catalog = serde_json::from_value(json!({"creators":[{"name":"viewer","flavors":[
            {"flavor":"default","ui":["terminal"],"open":[{"types":["*/*"],"rank":"fallback","many":true}]},
            {"flavor":"photo","ui":["terminal"],"open":[{"types":["image/*"],"rank":"default","many":false}]}
        ]}]}))
        .unwrap();
        assert_eq!(opener(&catalog, Some("image/png"), 1), Some("photo"));
        assert_eq!(opener(&catalog, Some("image/png"), 2), Some("default"));
        assert_eq!(opener(&catalog, Some("text/plain"), 1), Some("default"));
        assert!(inline("YQ==", 1).is_ok());
        assert!(inline("YWE=", 1).is_err());
        assert!(inline("**", 65536).is_err());
    }

    #[test]
    fn offer_keeps_stream_refs_private_and_sends_only_requested_items() {
        let files = items(&json!({"items":[
            {"kind":"file","name":"tea leaves","size":9,"ref":"drag:A"},
            {"kind":"file","name":"cup","ref":"drag:B"}
        ]}))
        .unwrap();
        let public = json!(files);
        assert_eq!(public[0]["name"], "tea leaves");
        assert!(public[1].get("ref").is_none());
        assert_eq!(requests(&json!([{"item":1,"ref":"drop:X"}]), &files, true).unwrap(), vec![(1, "drop:X".into())]);
        for rejected in [
            json!([{"item":2,"ref":"drop:X"}]),
            json!([{"item":0,"ref":"terminal"}]),
            json!([{"item":0,"ref":"drop:X"},{"item":0,"ref":"drop:Y"}]),
            json!([{"item":0,"ref":"drop:X"},{"item":1,"ref":"drop:X"}]),
        ] {
            assert!(requests(&rejected, &files, true).is_err());
        }
    }
}

impl Pane {
    pub(crate) fn has_browser_menu(&self) -> bool {
        self.info.flavor == "com.superlogical.fs.browser" && self.supports("menu")
    }

    pub(crate) async fn menu_at(&self, (x, y): Cell) -> Result<Vec<Value>, String> {
        if !self.has_browser_menu() {
            return Ok(Vec::new());
        }
        let result = self.call("menu", Some(json!({"at":{"x":x,"y":y}}))).await?;
        match result.get("items") {
            Some(Value::Array(rows)) => Ok(rows.clone()),
            None | Some(Value::Null) => Ok(Vec::new()),
            _ => Err("The file browser returned an invalid menu.".into()),
        }
    }

    pub(crate) async fn download_selection(&self) -> Result<(String, bool), String> {
        if self.is_terminal() {
            let path = self.selection().ok_or("Select a path in the terminal.")?;
            let home = self.block.lock().unwrap_or_else(|e| e.into_inner()).process.as_ref().and_then(|p| p.home.clone());
            let absolute = preview::resolve(&path, &self.pwd(), home.as_deref())?;
            return Ok((absolute, path.ends_with('/')));
        }
        let mut selected = items(&self.call("selected", None).await?)?;
        if selected.len() != 1 {
            return Err("Select one file or folder.".into());
        }
        let item = selected.remove(0);
        Ok((item.path.ok_or("The selected item has no path.")?, item.kind == "directory"))
    }
}
