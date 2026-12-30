//! A layer is one editable source file. Operation headers use comments so
//! editors can use the same syntax highlighting as the base modules.

use std::{
    collections::{BTreeMap, BTreeSet},
    ops::Range,
    path::Path,
    sync::Arc,
};

use anyhow::{Context, Result, bail, ensure};
use otalk_lang::{
    Inputs, Interface, Program,
    emit::Op,
    files::{self, APP, CHECKS},
    index::Declaration,
    lex::{self, Tok},
};
use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::{Files, HOST, Inspection, LayerConflict, Package, archive, compatible, label, package::check_assets, slug};

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct LayerInfo {
    pub id: String,
    pub name: String,
    pub app: String,
    pub origin: String,
    pub version: u32,
    pub host: [u32; 2],
    pub base: [u32; 2],
    #[serde(default)]
    pub requires: Vec<String>,
    #[serde(default)]
    pub access: Vec<String>,
    #[serde(default)]
    pub assets: Vec<String>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub settings: BTreeMap<String, Value>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Edit {
    pub kind: String,
    pub target: String,
    pub body: String,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Layer {
    pub(crate) info: LayerInfo,
    pub(crate) edits: Vec<Edit>,
    source: Arc<str>,
    starts: Vec<usize>,
    pub assets: Files,
}

#[derive(Clone, Debug, Serialize, PartialEq, Eq)]
pub struct Change {
    /// No layer means the publisher supplied this definition.
    pub layer: Option<String>,
    pub operation: String,
    pub sha256: String,
}

/// Keep the compiler span for editors and the source excerpt for plain text callers.
#[derive(Debug)]
pub struct LayerProblem {
    pub problem: otalk_lang::Problem,
    rendered: String,
}

impl std::fmt::Display for LayerProblem {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.rendered)
    }
}

impl std::error::Error for LayerProblem {}

#[derive(Clone, Debug, Default, Serialize)]
pub struct Effective {
    pub source: String,
    pub checks: String,
    pub spec: String,
    pub settings: BTreeMap<String, Value>,
    pub history: BTreeMap<String, Vec<Change>>,
    pub order: Vec<String>,
    pub access: BTreeSet<String>,
    pub base_sha256: String,
    pub layer_sha256: BTreeMap<String, String>,
    /// Grant comparison excludes the display name. The archive hash above
    /// still identifies the exact editable source, including that name.
    pub grant_sha256: BTreeMap<String, String>,
    pub layer_access: BTreeMap<String, Vec<String>>,
    #[serde(skip)]
    origins: Origins,
    #[serde(skip)]
    active_blocks: BTreeMap<String, Range<usize>>,
    #[serde(skip)]
    originals: BTreeMap<String, Arc<str>>,
    #[serde(skip)]
    editable: Vec<Fragment>,
    #[serde(skip)]
    spec_editable: Vec<Fragment>,
    #[serde(skip)]
    pub(crate) insertions: BTreeMap<usize, (usize, String)>,
    #[serde(skip)]
    pub assets: Files,
    #[serde(skip)]
    overrides: BTreeSet<String>,
}

impl Layer {
    pub fn parse(text: &str) -> Result<Self> {
        ensure!(text.len() <= archive::MAX_SOURCE, "The layer exceeds {} bytes.", archive::MAX_SOURCE);
        ensure!(files::split(text, APP).len() == 1, "A layer must fit in one source file.");
        let mut lines = text.split_inclusive('\n');
        let header = lines.next().and_then(|l| l.trim().strip_prefix("// @layer ")).context("Start the layer with // @layer and its JSON header.")?;
        let info: LayerInfo = serde_json::from_str(header).context("Cannot read the layer header")?;
        slug(&info.id)?;
        crate::app_id(&info.app)?;
        label(&info.name, "the layer")?;
        label(&info.origin, "the layer's origin")?;
        ensure!(info.version > 0 && info.base[0] > 0 && info.base[0] <= info.base[1], "Check the layer's version and base range.");
        compatible(info.host, HOST, "host API")?;
        let mut unique = BTreeSet::new();
        for id in &info.requires {
            slug(id)?;
            ensure!(unique.insert(id) && id != &info.id, "Layer {id} is a repeated or circular requirement.");
        }
        for operation in &info.access {
            label(operation, "the access request")?;
        }
        ensure!(header.len() <= 64 * 1024, "Shorten the layer header to 64 KiB.");
        for (name, value) in &info.settings {
            label(name, "the setting")?;
            ensure!(matches!(value, Value::Number(_) | Value::String(_) | Value::Bool(_)), "Use a number, text or a boolean for {name}.");
        }
        let mut edits: Vec<Edit> = Vec::new();
        let mut starts = Vec::new();
        let mut offset = text.find('\n').map_or(text.len(), |n| n + 1);
        let mut seen = BTreeSet::new();
        for (i, line) in lines.enumerate() {
            offset += line.len();
            if let Some(op) = line.trim().strip_prefix("// @").filter(|s| !s.starts_with("anchor ")) {
                let (kind, target) = op.split_once(' ').unwrap_or((op, ""));
                match kind {
                    "spec" | "checks" => ensure!(target.is_empty(), "Remove the argument after @{kind}."),
                    "add" | "before" | "after" | "replace" | "extend" | "setting" => {
                        let line = i + 2;
                        if target.is_empty() && kind == "add" {
                            bail!("Name the new block after @add on line {line}, for example // @add display-choice.");
                        }
                        slug(target).map_err(|e| anyhow::anyhow!("@{kind} on line {line} needs an ID. {e}"))?;
                    }
                    _ => bail!("Unknown layer operation on line {}.", i + 2),
                }
                ensure!(seen.insert((kind, target)), "The layer repeats @{op}.");
                starts.push(offset);
                edits.push(Edit { kind: kind.into(), target: target.into(), body: String::new() });
            } else if let Some(edit) = edits.last_mut() {
                edit.body.push_str(line);
            } else {
                ensure!(line.trim().is_empty() || line.trim().starts_with("//"), "Add an operation header before line {}.", i + 2);
            }
        }
        ensure!(!edits.is_empty(), "Add at least one operation to the layer.");
        for edit in &edits {
            ensure!(!edit.body.trim().is_empty(), "The @{} operation needs a body.", edit.kind);
        }
        Ok(Layer { info, edits, starts, source: text.into(), assets: Files::new() })
    }

    pub fn open(path: impl AsRef<Path>) -> Result<Self> {
        let bytes = archive::read(path.as_ref(), archive::MAX_ARCHIVE)?;
        if bytes.starts_with(b"otalk\0") {
            Self::from_files(archive::decode(&bytes)?)
        } else {
            let layer = Layer::parse(str::from_utf8(&bytes)?)?;
            ensure!(layer.info.assets.is_empty(), "Open the packed layer to include its assets.");
            Ok(layer)
        }
    }

    pub(crate) fn from_files(mut files: Files) -> Result<Self> {
        let source = files.remove("layer.otalk").context("This package has no layer.otalk.")?;
        let mut layer = Self::parse(str::from_utf8(&source)?)?;
        layer.assets = files;
        layer.validate_assets()?;
        Ok(layer)
    }

    fn validate_assets(&self) -> Result<()> {
        ensure!(self.assets.keys().all(|name| name.starts_with("assets/")), "Put layer assets in assets/.");
        check_assets(&self.info.assets, self.assets.keys())?;
        if !self.assets.is_empty() {
            archive::check_files(&self.assets)?;
        }
        Ok(())
    }

    pub(crate) fn all_files(&self) -> Result<Files> {
        self.validate_assets()?;
        let mut files = self.assets.clone();
        files.insert("layer.otalk".into(), self.source.as_bytes().to_vec());
        archive::check_files(&files)?;
        Ok(files)
    }

    fn grant_digest(&self, files: &mut Files) -> Result<String> {
        let (_, body) = self.source.split_once('\n').context("The layer has no body.")?;
        let mut info = self.info.clone();
        info.name.clear();
        let mut source = serde_json::to_vec(&info)?;
        source.push(b'\n');
        source.extend_from_slice(body.as_bytes());
        files.insert("layer.otalk".into(), source);
        Ok(archive::digest(&archive::encode(files)?))
    }

    pub fn inspect(&self) -> Result<Inspection> {
        let m = &self.info;
        let files = self.all_files()?;
        Ok(Inspection {
            kind: "layer".into(),
            base: Some(m.base),
            requires: m.requires.clone(),
            settings: m.settings.clone(),
            id: m.id.clone(),
            name: m.name.clone(),
            publisher: m.origin.clone(),
            version: m.version,
            host: m.host,
            dependencies: BTreeMap::from([(m.app.clone(), m.base[0])]),
            operations: self.edits.iter().map(|e| format!("{} {}", e.kind, e.target).trim_end().to_owned()).collect(),
            access: m.access.clone(),
            files: files.iter().map(|(name, b)| (name.clone(), b.len())).collect(),
            sha256: archive::digest(&archive::encode(&files)?),
        })
    }

    pub(crate) fn added_settings(&self) -> impl Iterator<Item = String> + '_ {
        self.edits.iter().filter(|e| e.kind == "add").filter_map(|e| {
            let tokens = lex::lex(&e.body).ok()?;
            let mut code = tokens.iter().filter(|t| !matches!(t.tok, Tok::Doc(_)));
            if code.next()?.at.of(&e.body) != "setting" {
                return None;
            }
            Some(code.next()?.at.of(&e.body).to_owned())
        })
    }

    pub fn source(&self) -> &str {
        &self.source
    }

    /// Operations that need an existing declaration or insertion point.
    /// A layer can also add new declarations, checks and rules of its own.
    pub fn targets(&self) -> impl Iterator<Item = (&str, &str)> {
        self.edits.iter().filter(|edit| !edit.target.is_empty() && edit.kind != "add").map(|edit| (edit.kind.as_str(), edit.target.as_str()))
    }

    /// The layer's own rules can describe it even while it is disabled.
    pub fn specification(&self) -> Option<&str> {
        self.edits.iter().find(|edit| edit.kind == "spec").map(|edit| edit.body.as_str())
    }

    /// Byte range of the `// @checks` body in [`Self::source`], excluding its header.
    pub fn checks_range(&self) -> Option<Range<usize>> {
        self.edits.iter().zip(&self.starts).find_map(|(edit, &start)| (edit.kind == "checks").then_some(start..start + edit.body.len()))
    }

    pub fn info(&self) -> &LayerInfo {
        &self.info
    }

    /// Only the values explicitly supplied here travel with the file.
    /// Preview exposes the names and values before anyone sends it.
    pub fn with_settings(&self, settings: BTreeMap<String, Value>) -> Result<Self> {
        self.with_header(LayerInfo { settings, ..self.info.clone() })
    }

    pub fn duplicate(&self, id: &str, name: &str) -> Result<Self> {
        ensure!(id != self.info.id, "Choose a new ID for the copy.");
        let info = LayerInfo { id: id.into(), name: name.into(), origin: "local".into(), version: 1, ..self.info.clone() };
        self.with_header(info)
    }

    pub fn rename(&self, name: &str) -> Result<Self> {
        self.with_header(LayerInfo { name: name.into(), ..self.info.clone() })
    }

    pub(crate) fn with_header(&self, info: LayerInfo) -> Result<Self> {
        let (_, body) = self.source.split_once('\n').context("The layer has no operations.")?;
        let mut out = Self::parse(&format!("// @layer {}\n{body}", serde_json::to_string(&info)?))?;
        out.assets.clone_from(&self.assets);
        Ok(out)
    }

    pub(crate) fn rebuild(info: &LayerInfo, edits: &[Edit], assets: Files) -> Result<Self> {
        let mut out = format!("// @layer {}\n", serde_json::to_string(info)?);
        for edit in edits {
            let op = format!("// @{} {}", edit.kind, edit.target);
            append(&mut out, op.trim_end());
            append(&mut out, &edit.body);
        }
        let mut layer = Self::parse(&out)?;
        layer.assets = assets;
        layer.validate_assets()?;
        Ok(layer)
    }
}

fn append(text: &mut String, extra: &str) -> usize {
    if !text.is_empty() && !text.ends_with('\n') {
        text.push('\n');
    }
    let start = text.len();
    text.push_str(extra);
    if !text.ends_with('\n') {
        text.push('\n');
    }
    start
}

fn ordered<'a>(layers: &[&'a Layer]) -> Result<Vec<&'a Layer>> {
    ensure!(layers.len() <= crate::MAX_FILES, "Too many enabled layers.");
    let mut ids = BTreeSet::new();
    for layer in layers {
        ensure!(ids.insert(&layer.info.id), "Two layers have the ID {}.", layer.info.id);
    }
    for layer in layers {
        for id in &layer.info.requires {
            ensure!(ids.contains(id), "Enable {id} before {}.", layer.info.id);
        }
    }
    let mut order = Vec::new();
    let mut done = BTreeSet::new();
    while order.len() != layers.len() {
        let Some(next) = layers.iter().copied().find(|l| !done.contains(&l.info.id) && l.info.requires.iter().all(|r| done.contains(r))) else {
            let remaining = ids.difference(&done).map(|id| id.as_str()).collect::<Vec<_>>().join(", ");
            bail!("These layers depend on each other in a cycle. Check {remaining}.");
        };
        order.push(next);
        done.insert(&next.info.id);
    }
    Ok(order)
}

/// Each fragment maps a run of composed source to the original layer file.
/// A generated identifier occupies one run regardless of its new length.
#[derive(Clone, Debug)]
struct Fragment {
    composed: Range<usize>,
    layer: Arc<str>,
    original: Range<usize>,
}

#[derive(Clone)]
struct Body {
    layer: Arc<str>,
    original: Range<usize>,
    names: BTreeMap<usize, (usize, usize)>,
}

impl Body {
    fn rename(&mut self, at: otalk_lang::Span, name: &str) {
        // A later extension can rename a declaration a second time.
        self.names.entry(at.start as usize).or_insert((at.end as usize, name.len())).1 = name.len();
    }

    fn emit(&self, at: usize, end: usize, out: &mut Vec<Fragment>) {
        let mut pos = at;
        let mut offset = 0;
        let mut add = |to: usize, width: usize| {
            if width != 0 {
                out.push(Fragment { composed: pos..pos + width, layer: self.layer.clone(), original: self.original.start + offset..self.original.start + to });
                pos += width;
            }
            offset = to;
        };
        let mut last = 0;
        for (&start, &(stop, width)) in &self.names {
            add(start, start - last);
            add(stop, width);
            last = stop;
        }
        add(self.original.len(), self.original.len() - last);
        if pos < end {
            out.push(Fragment { composed: pos..end, layer: self.layer.clone(), original: self.original.end..self.original.end });
        }
    }
}

#[derive(Default)]
struct Definition {
    body: String,
    origin: Option<Body>,
    earlier: Vec<(String, Option<Body>)>,
    replaced_by: Option<String>,
}

fn definitions(source: &str) -> Result<BTreeMap<String, Definition>> {
    let mut blocks = BTreeMap::new();
    let mut current: Option<(&str, String)> = None;
    for line in source.split_inclusive('\n') {
        if let Some(id) = line.trim().strip_prefix("// @id ") {
            slug(id)?;
            ensure!(current.is_none(), "Close the preceding definition with // @end before {id}.");
            current = Some((id, String::new()));
        } else if line.trim() == "// @end" {
            let (id, body) = current.take().context("A definition ends without a matching // @id.")?;
            ensure!(!body.trim().is_empty(), "Definition {id} is empty.");
            ensure!(blocks.insert(id.into(), Definition { body, ..Default::default() }).is_none(), "Duplicate definition ID {id}.");
        } else if let Some((_, body)) = current.as_mut() {
            body.push_str(line);
        }
    }
    ensure!(current.is_none(), "Close the last definition with // @end.");
    Ok(blocks)
}

/// Compare the callable interface independently of the local function name.
/// A renamed declaration keeps its stable ID and binds the new body there.
fn declaration(text: &str, setting: bool) -> Result<(Vec<Tok>, lex::Token)> {
    let mut tokens = lex::lex(text).map_err(|p| anyhow::anyhow!(p.say))?.into_iter().filter(|t| !matches!(t.tok, Tok::Doc(_)));
    let kind = tokens.next().context("The declaration is missing.")?;
    let word = kind.at.of(text);
    ensure!(if setting { word == "setting" } else { matches!(word, "fn" | "view" | "action" | "task") }, "Expected a named {}.", if setting { "setting" } else { "function or view" });
    let name = tokens.next().filter(|t| matches!(t.tok, Tok::Name(_))).context("Give the declaration a name.")?;
    let mut signature = vec![kind.tok];
    for token in tokens {
        if matches!(token.at.of(text), "{" | "for") || setting && matches!(token.at.of(text), "=" | "in") {
            break;
        }
        signature.push(token.tok);
    }
    Ok((signature, name))
}

fn calls(text: &str, offset: usize, depth: usize, visit: &mut dyn FnMut(&str, otalk_lang::Span)) -> Result<()> {
    ensure!(depth < 64, "Too many nested expressions in the replacement.");
    let tokens = lex::lex_from(text, offset).map_err(|p| anyhow::anyhow!(p.say))?;
    for pair in tokens.windows(2) {
        match &pair[0].tok {
            Tok::Name(name) if pair[1].tok == Tok::Sign("(") => visit(name, pair[0].at),
            Tok::Text(parts) => {
                for part in parts {
                    if let lex::Piece::Code { at, source } = part {
                        calls(source, *at, depth + 1, visit)?;
                    }
                }
            }
            _ => {}
        }
    }
    Ok(())
}

impl Definition {
    fn apply(&mut self, mut origin: Body, edit: &Edit, overrides: &mut BTreeSet<String>) -> Result<()> {
        let layer = origin.layer.clone();
        let setting = edit.kind == "setting";
        let (was, old) = declaration(&self.body, setting)?;
        let (next, new) = declaration(&edit.body, setting)?;
        ensure!(was == next, "The {} layer changes the type of {}.", layer, edit.target);
        let name = old.at.of(&self.body);
        let local = new.at.of(&edit.body);
        let mut base = Vec::new();
        let mut recursive = false;
        calls(&edit.body, 0, 0, &mut |word, at| {
            if at != new.at && (word == local || word == name) {
                recursive = true;
            } else if word == "base" {
                base.push(at);
            }
        })?;
        ensure!(!recursive, "The replacement for {name} calls itself. Call base(...) to use the previous definition.");
        if edit.kind == "extend" {
            ensure!(!base.is_empty(), "Use base(...) to extend {name}. To replace it, use @replace.");
        } else {
            if let Some(other) = &self.replaced_by {
                bail!("{other} and {layer} both replace {}. Choose which one to keep.", edit.target);
            }
            self.replaced_by = Some(layer.to_string());
        }
        let mut body = edit.body.clone();
        if !base.is_empty() {
            ensure!(!setting, "A setting has no base function.");
            let alias = format!("otalk_base_{}_{}", layer.replace('-', "_"), edit.target.replace('-', "_"));
            let mut previous = self.body.clone();
            previous.replace_range(old.at.start as usize..old.at.end as usize, &alias);
            if let Some(prior) = &mut self.origin {
                prior.rename(old.at, &alias);
            }
            self.earlier.push((previous, self.origin.take()));
            for call in base.into_iter().rev() {
                origin.rename(call, &alias);
                body.replace_range(call.start as usize..call.end as usize, &alias);
            }
        }
        origin.rename(new.at, name);
        body.replace_range(new.at.start as usize..new.at.end as usize, name);
        if !setting {
            overrides.insert(name.into());
        }
        self.body = body;
        self.origin = Some(origin);
        Ok(())
    }
}

#[derive(Clone, Debug, Default)]
struct Origins(BTreeMap<usize, (usize, String)>);

impl Origins {
    fn mark(&mut self, start: usize, end: usize, owner: Option<&str>) {
        let Some(owner) = owner else { return };
        if let Some(mut last) = self.0.last_entry() {
            let (to, layer) = last.get_mut();
            if *to == start && layer == owner {
                *to = end;
                return;
            }
        }
        self.0.insert(start, (end, owner.into()));
    }

    fn at(&self, byte: usize) -> Option<&str> {
        let (_, (end, owner)) = self.0.range(..=byte).next_back()?;
        (byte < *end).then_some(owner)
    }
}

type Inserts<'a> = Vec<(Body, &'a str)>;

fn preview_png(name: &str, bytes: &[u8]) -> bool {
    name.starts_with("assets/") && name.rsplit_once('.').is_some_and(|(_, ext)| ext.eq_ignore_ascii_case("png")) && bytes.starts_with(b"\x89PNG\r\n\x1a\n")
}

impl Effective {
    /// The next layer edits the current body. Earlier bodies renamed for
    /// base(...) share the same marker but stay outside that edit.
    pub fn layer_declarations<'a>(&self, program: &'a Program, id: &str) -> &'a [Declaration] {
        let Some(block) = self.active_blocks.get(id) else { return &[] };
        let mut block = block.clone();
        // The composer inserts code at anchors after rendering the bodies.
        for (&at, (end, _)) in &self.insertions {
            if at >= block.end {
                break;
            }
            if at < block.start {
                block.start += end - at;
            }
            block.end += end - at;
        }
        let index = |at: usize| program.declarations.partition_point(|d| (d.at.start as usize) < at);
        let members = &program.declarations[index(block.start)..index(block.end)];
        let Some(first) = members.first() else { return &[] };
        if members.iter().any(|d| d.at.end as usize > block.end) {
            return &[];
        }
        // The source index assigns the ID to the last declaration. The
        // composer validates a layer against the first one instead.
        let Some(text) = self.source.get(block) else { return &[] };
        let Ok((_, name)) = declaration(text, first.kind == "setting") else { return &[] };
        if name.at.of(text) != first.name {
            return &[];
        }
        members
    }

    /// Pack the pictures from the base and enabled layers for one side of Compare.
    pub fn preview_archive(mut self) -> Result<Option<Vec<u8>>> {
        self.assets.retain(|name, bytes| preview_png(name, bytes));
        (!self.assets.is_empty()).then(|| archive::encode(&self.assets)).transpose()
    }

    pub fn read_preview_archive(bytes: &[u8]) -> Result<BTreeMap<String, Vec<u8>>> {
        let files = archive::decode(bytes)?;
        ensure!(files.iter().all(|(name, data)| preview_png(name, data)), "A comparison archive can contain only PNG pictures from assets/.");
        Ok(files)
    }

    /// Byte offsets refer to Program.source. Base code and host helpers
    /// have no layer. The host derives these spans as it composes the app.
    pub fn layer_at(&self, byte: usize) -> Option<&str> {
        self.origins.at(byte)
    }

    pub fn origins(&self) -> impl Iterator<Item = (otalk_lang::Span, &str)> {
        self.origins.0.iter().map(|(&start, (end, layer))| (otalk_lang::Span::new(start, *end), layer.as_str()))
    }

    pub fn layer_source(&self, layer: &str) -> Option<&str> {
        self.originals.get(layer).map(AsRef::as_ref)
    }

    /// Composed span, layer ID, editable file contents and byte range in that file.
    pub fn editable_origins(&self) -> impl Iterator<Item = (otalk_lang::Span, &str, &str, Range<usize>)> {
        self.fragments(&self.editable)
    }

    /// Map spans in the composed spec to the original `// @spec` bodies.
    /// The tuple fields match [`Self::editable_origins`].
    pub fn spec_origins(&self) -> impl Iterator<Item = (otalk_lang::Span, &str, &str, Range<usize>)> {
        self.fragments(&self.spec_editable)
    }

    fn fragments<'a>(&'a self, fragments: &'a [Fragment]) -> impl Iterator<Item = (otalk_lang::Span, &'a str, &'a str, Range<usize>)> {
        fragments.iter().map(|f| (otalk_lang::Span::new(f.composed.start, f.composed.end), f.layer.as_ref(), self.originals[&*f.layer].as_ref(), f.original.clone()))
    }

    /// An anchor can split a definition supplied by an earlier layer.
    /// Advance both offsets together until an insertion, then advance
    /// only the offset in the composed file by the amount inserted.
    fn map_definitions(&mut self, definitions: Vec<Fragment>) {
        let mut inserts = self.insertions.iter().peekable();
        let mut shift = 0;
        for mut run in definitions {
            while let Some((&at, (end, _))) = inserts.next_if(|(at, _)| **at < run.composed.end + shift) {
                if at > run.composed.start + shift {
                    let split = run.original.start + (at - run.composed.start - shift);
                    self.editable.push(Fragment { composed: run.composed.start + shift..at, layer: run.layer.clone(), original: run.original.start..split });
                    run.original.start = split;
                    run.composed.start = at - shift;
                }
                shift += end - at;
            }
            run.composed = run.composed.start + shift..run.composed.end + shift;
            self.editable.push(run);
        }
    }

    fn insert_code(&mut self, origin: Body, body: &str, key: String) {
        let start = self.source.len();
        append(&mut self.source, body);
        let end = self.source.len();
        self.origins.mark(start, end, Some(&origin.layer));
        self.insertions.insert(start, (end, key));
        origin.emit(start, end, &mut self.editable);
    }

    fn add_code(&mut self, text: &str, owner: Option<&str>) {
        let from = self.source.len();
        self.source.push_str(text);
        self.origins.mark(from, self.source.len(), owner);
    }

    fn record(&mut self, key: &str, layer: Option<&str>, operation: &str, body: &str) {
        self.history.entry(key.into()).or_default().push(Change { layer: layer.map(String::from), operation: operation.into(), sha256: archive::digest(body.as_bytes()) });
    }

    /// Check static calls after the compiler has resolved the function names.
    /// An override can call a helper that ends up calling the override again.
    pub fn verify(&self, program: &Program) -> Result<()> {
        ensure!(self.matches(&program.source, program.ends), "The checked program belongs to a different revision. Run the checks again.");
        program.audit_layers(|span| self.layer_at(span.start as usize).map(str::to_owned)).map_err(|problem| LayerProblem { rendered: problem.show(&program.source), problem })?;
        for (i, func) in program.funcs.iter().enumerate() {
            if !self.overrides.contains(&*func.name) {
                continue;
            }
            let mut todo = vec![i];
            let mut seen = BTreeSet::new();
            while let Some(index) = todo.pop() {
                if !seen.insert(index) {
                    continue;
                }
                for op in &program.funcs[index].ops {
                    if let Op::Call(to) | Op::Closure(to) = *op {
                        ensure!(to as usize != i, "The replacement for {} calls itself through another definition.", func.name);
                        todo.push(to as usize);
                    }
                }
            }
        }
        Ok(())
    }

    pub(crate) fn matches(&self, source: &str, ends: usize) -> bool {
        ends == self.source.len() && source.strip_prefix(&self.source).is_some_and(|rest| if self.checks.is_empty() { rest.is_empty() } else { rest.strip_prefix('\n') == Some(&self.checks) })
    }

    pub fn compile(&self, others: &[Interface]) -> Result<Program> {
        let inputs = Inputs { app: &self.source, checks: &self.checks, others, ..Default::default() };
        let program = otalk_lang::compile(inputs).map_err(|failed| anyhow::anyhow!(failed.show()))?;
        self.verify(&program)?;
        Ok(program)
    }
}

impl Package {
    fn modules(&self, main: &str) -> Result<String> {
        let mut modules = vec![(main, str::from_utf8(&self.files[main])?)];
        for (name, data) in &self.files {
            if files::is_name(name) && files::is_checks(name) == (main == CHECKS) {
                modules.push((name, str::from_utf8(data)?));
            }
        }
        Ok(files::join(&modules))
    }

    pub fn effective(&self, layers: &[Layer]) -> Result<Effective> {
        self.compose(&layers.iter().collect::<Vec<_>>())
    }

    pub(crate) fn compose(&self, layers: &[&Layer]) -> Result<Effective> {
        let base_sha256 = archive::digest(&self.bytes()?);
        let mut source = self.modules(APP)?;
        let mut blocks = definitions(&source)?;
        let mut result = Effective {
            checks: self.modules(CHECKS)?,
            base_sha256,
            spec: str::from_utf8(&self.files["spec.md"])?.into(),
            access: self.manifest.access.iter().cloned().collect(),
            assets: self.files.iter().filter(|(name, _)| name.starts_with("assets/")).map(|(name, b)| (name.clone(), b.clone())).collect(),
            ..Default::default()
        };
        for (name, block) in &blocks {
            result.record(name, None, "base", &block.body);
        }
        let mut insertions = BTreeMap::<&str, (Inserts, Inserts)>::new();
        let mut checks = Vec::new();
        let mut bytes = source.len() + result.checks.len();
        for layer in ordered(layers)? {
            let info = &layer.info;
            let owner = &info.id;
            ensure!(info.app == self.manifest.id, "Layer {owner} belongs to {}.", info.app);
            compatible(info.base, self.manifest.version, &self.manifest.id)?;
            bytes += layer.source.len();
            ensure!(bytes <= archive::MAX_SOURCE, "The combined source exceeds {} bytes.", archive::MAX_SOURCE);
            result.order.push(owner.clone());
            let mut files = layer.all_files()?;
            result.layer_sha256.insert(owner.clone(), archive::digest(&archive::encode(&files)?));
            result.grant_sha256.insert(owner.clone(), layer.grant_digest(&mut files)?);
            result.layer_access.insert(owner.clone(), info.access.clone());
            result.access.extend(info.access.iter().cloned());
            for (name, value) in &info.settings {
                if result.settings.insert(name.clone(), value.clone()).is_some() {
                    return Err(LayerConflict::new(owner, name, format!("Two layers set {name}. Keep one value.")).into());
                }
                result.record(&format!("setting:{name}"), Some(owner), "setting", &value.to_string());
            }
            for (name, asset) in &layer.assets {
                if let Some(existing) = result.assets.get(name) {
                    if existing != asset {
                        return Err(LayerConflict::new(owner, name, format!("Two sources supply different copies of {name}.")).into());
                    }
                } else {
                    result.assets.insert(name.clone(), asset.clone());
                }
            }
            if !result.assets.is_empty() {
                archive::check_files(&result.assets)?;
            }
            let module = format!("layer-{owner}.otalk");
            let test_file = format!("layer-{owner}.checks.otalk");
            ensure!(!self.files.contains_key(&module) && !self.files.contains_key(&test_file), "The layer {owner} conflicts with a module name.");
            let mut extra = String::new();
            result.originals.insert(owner.clone(), layer.source.clone());
            let identity: Arc<str> = owner.as_str().into();
            for (edit, &offset) in layer.edits.iter().zip(&layer.starts) {
                let origin = Body { layer: identity.clone(), original: offset..offset + edit.body.len(), names: BTreeMap::new() };
                let target = &edit.target;
                let kind = edit.kind.as_str();
                let key = match kind {
                    "spec" => {
                        let start = append(&mut result.spec, &edit.body);
                        origin.emit(start, result.spec.len(), &mut result.spec_editable);
                        "spec".to_owned()
                    }
                    "checks" => {
                        append(&mut result.checks, &format!("//// {test_file}"));
                        let start = result.checks.len();
                        append(&mut result.checks, &edit.body);
                        checks.push((start, result.checks.len(), origin));
                        "checks".to_owned()
                    }
                    "before" | "after" => {
                        let (before, after) = insertions.entry(target).or_default();
                        (if kind == "before" { before } else { after }).push((origin, &edit.body));
                        format!("anchor:{target}")
                    }
                    "add" => {
                        let block = Definition { body: edit.body.clone(), origin: Some(origin), ..Default::default() };
                        if blocks.insert(target.clone(), block).is_some() {
                            return Err(LayerConflict::new(owner, target, format!("Duplicate definition ID {target}.")).into());
                        }
                        append(&mut extra, &format!("// @id {target}\n// @end"));
                        target.clone()
                    }
                    _ => {
                        let block = blocks.get_mut(target).ok_or_else(|| LayerConflict::new(owner, target, format!("The layer {owner} needs the missing definition {target}.")))?;
                        block.apply(origin, edit, &mut result.overrides).map_err(|e| LayerConflict::new(owner, target, e.to_string()))?;
                        target.clone()
                    }
                };
                result.record(&key, Some(owner), kind, &edit.body);
            }
            if !extra.is_empty() {
                append(&mut source, &format!("//// {module}"));
                append(&mut source, &extra);
            }
        }

        // Render each definition once. Inserting anchors afterwards lets a
        // layer target a view contributed by a prerequisite.
        let mut merged = String::new();
        let mut origins = Origins::default();
        let mut runs = Vec::new();
        let mut inside = false;
        let mut trailing = None;
        for line in source.split_inclusive('\n') {
            if let Some(id) = line.trim().strip_prefix("// @id ") {
                let block = &blocks[id];
                append(&mut merged, line);
                let mut emit = |body: &str, origin: &Option<Body>| {
                    let start = append(&mut merged, body);
                    if let Some(origin) = origin {
                        origins.mark(start, merged.len(), Some(&origin.layer));
                        origin.emit(start, merged.len(), &mut runs);
                    }
                    start..merged.len()
                };
                for (body, origin) in &block.earlier {
                    emit(body, origin);
                }
                result.active_blocks.insert(id.to_owned(), emit(&block.body, &block.origin));
                trailing = block.origin.as_ref();
                inside = true;
            } else {
                if line.trim() == "// @end" {
                    inside = false;
                    // EOF fixes for an unfinished @add point past this marker.
                    if let Some(origin) = trailing.take() {
                        let end = origin.original.end;
                        runs.push(Fragment { composed: merged.len()..merged.len() + line.len(), layer: origin.layer.clone(), original: end..end });
                    }
                }
                if !inside {
                    merged.push_str(line);
                }
            }
        }
        let mut anchors = BTreeSet::new();
        let mut at = 0;
        for line in merged.split_inclusive('\n') {
            let owner = origins.at(at);
            at += line.len();
            if let Some(id) = line.trim().strip_prefix("// @anchor ") {
                slug(id)?;
                ensure!(anchors.insert(id), "Two anchors have the ID {id}.");
                let (before, after) = insertions.remove(id).unwrap_or_default();
                for (origin, body) in before {
                    result.insert_code(origin, body, format!("before:{id}"));
                }
                result.add_code(line, owner);
                for (origin, body) in after {
                    result.insert_code(origin, body, format!("after:{id}"));
                }
            } else {
                result.add_code(line, owner);
            }
        }
        result.map_definitions(runs);
        let offset = result.source.len() + 1;
        for (start, end, origin) in checks {
            result.origins.mark(offset + start, offset + end, Some(&origin.layer));
            origin.emit(offset + start, offset + end, &mut result.editable);
        }
        if let Some((id, (before, after))) = insertions.first_key_value() {
            let owner = before.first().or_else(|| after.first()).map_or("", |(origin, _)| origin.layer.as_ref());
            return Err(LayerConflict::new(owner, id, format!("The app has no anchor named {id}.")).into());
        }
        Ok(result)
    }
}

impl Package {
    pub(crate) fn published_blocks(&self) -> Result<BTreeMap<String, String>> {
        Ok(definitions(&self.modules(APP)?)?.into_iter().map(|(id, def)| (id, def.body)).collect())
    }
}

pub(crate) fn renamed(old: &str, local: &str, incoming: &str) -> Option<String> {
    let setting = old.trim_start().starts_with("setting ");
    let (previous, a) = declaration(old, setting).ok()?;
    let (here, b) = declaration(local, setting).ok()?;
    let (there, c) = declaration(incoming, setting).ok()?;
    if previous != here || previous != there {
        return None;
    }
    let name = c.at.of(incoming);
    let mut check = old.to_owned();
    check.replace_range(a.at.start as usize..a.at.end as usize, name);
    if check != incoming {
        return None;
    }
    let mut result = local.to_owned();
    result.replace_range(b.at.start as usize..b.at.end as usize, name);
    Some(result)
}

/// Move body-only edits into a newer copy of a module. A change outside
/// stable markers needs a decision if the publisher also edited that file.
pub(crate) fn apply_changes(old: &str, local: &str, incoming: &str) -> Result<Option<String>> {
    fn outside(source: &str) -> String {
        let mut keep = true;
        let mut text = String::new();
        for line in source.split_inclusive('\n') {
            if line.trim() == "// @end" {
                keep = true;
            }
            if keep {
                text.push_str(line);
            }
            if line.trim().starts_with("// @id ") {
                keep = false;
            }
        }
        text
    }
    if outside(old) != outside(local) {
        return Ok(None);
    }
    let old = definitions(old)?;
    let mut local = definitions(local)?;
    let upstream = definitions(incoming)?;
    for (id, def) in &mut local {
        let Some(was) = old.get(id) else { return Ok(None) };
        let Some(now) = upstream.get(id) else {
            if def.body != was.body {
                return Ok(None);
            }
            continue;
        };
        if def.body == was.body {
            def.body.clone_from(&now.body);
        } else if def.body != now.body && was.body != now.body {
            let Some(moved) = renamed(&was.body, &def.body, &now.body) else { return Ok(None) };
            def.body = moved;
        }
    }
    let mut output = String::new();
    let mut keep = true;
    for line in incoming.split_inclusive('\n') {
        if line.trim() == "// @end" {
            keep = true;
        }
        if keep {
            output.push_str(line);
        }
        if let Some(id) = line.trim().strip_prefix("// @id ")
            && let Some(def) = local.get(id)
        {
            output.push_str(&def.body);
            keep = false;
        }
    }
    Ok(Some(output))
}
