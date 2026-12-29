//! Decode a program panel request before the host looks up a panel or upload.

use std::{collections::BTreeMap, fmt};

use anyhow::{Result, anyhow, ensure};
use base64::{Engine, engine::general_purpose::STANDARD};
use serde::{Deserialize, Deserializer, de};

pub(super) const MAX_PAYLOAD: usize = 2 << 20;
pub(super) const CHUNK_BYTES: usize = 96 << 10;
const MAX_SOURCE: usize = 128 << 10;
const MAX_SAVED: usize = 256 << 10;
const MAX_ASSETS: usize = 16;
const ASSET_BYTES: usize = 1 << 20;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub(super) enum Mode {
    #[default]
    Panel,
    Form,
    Approval,
}

#[derive(Deserialize)]
#[serde(tag = "op", rename_all = "snake_case", deny_unknown_fields)]
pub(super) enum Request {
    Probe,
    Open {
        source: String,
        #[serde(default, deserialize_with = "read_mode")]
        mode: Mode,
        #[serde(default, deserialize_with = "read_assets")]
        assets: BTreeMap<String, Vec<u8>>,
        #[serde(default, deserialize_with = "read_saved")]
        saved: Option<serde_json::Value>,
    },
    Update {
        panel: String,
        source: String,
        #[serde(default, deserialize_with = "read_assets")]
        assets: BTreeMap<String, Vec<u8>>,
    },
    Next {
        panel: String,
        #[serde(default)]
        wait: bool,
    },
    Close {
        panel: String,
    },
    Begin {
        size: usize,
    },
    Chunk {
        upload: String,
        index: usize,
        #[serde(deserialize_with = "read_chunk")]
        data: Vec<u8>,
    },
    Commit {
        upload: String,
    },
}

pub(super) fn parse(payload: &str) -> Result<Request> {
    ensure!(payload.len() <= MAX_PAYLOAD, "A panel request can contain up to 2 MiB.");
    ensure!(payload.trim_start().starts_with('{'), "Supply one JSON object for the panel request.");
    // Serde's type errors can quote the supplied source or picture.
    let request: Request = serde_json::from_str(payload).map_err(|_| anyhow!("Check the panel operation and its arguments."))?;
    if let Request::Open { source, .. } | Request::Update { source, .. } = &request {
        ensure!(source.len() <= MAX_SOURCE && !source.trim().is_empty(), "Supply up to 128 KiB of OTalk source.");
    }
    match &request {
        Request::Probe => {
            // Serde ignores extra fields on an internally tagged unit variant.
            #[derive(Deserialize)]
            #[serde(deny_unknown_fields)]
            struct Probe {
                #[serde(rename = "op")]
                _op: String,
            }
            serde_json::from_str::<Probe>(payload).map_err(|_| anyhow!("A probe takes no arguments."))?;
        }
        Request::Open { .. } => {}
        Request::Update { panel, .. } | Request::Next { panel, .. } | Request::Close { panel } => check_handle(panel)?,
        Request::Begin { size } => ensure!((1..=MAX_PAYLOAD).contains(size), "Supply the upload size in bytes, up to 2 MiB."),
        Request::Chunk { upload, index, data } => {
            check_handle(upload)?;
            ensure!(*index < MAX_PAYLOAD.div_ceil(CHUNK_BYTES) && *index * CHUNK_BYTES + data.len() <= MAX_PAYLOAD, "This chunk falls outside the panel upload.");
        }
        Request::Commit { upload } => check_handle(upload)?,
    }
    Ok(request)
}

fn check_handle(handle: &str) -> Result<()> {
    ensure!(handle.len() == 32 && handle.bytes().all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b)), "Check the panel or upload ID.");
    Ok(())
}

fn read_mode<'de, D: Deserializer<'de>>(input: D) -> Result<Mode, D::Error> {
    match String::deserialize(input)?.as_str() {
        "panel" => Ok(Mode::Panel),
        "form" => Ok(Mode::Form),
        "approval" => Ok(Mode::Approval),
        _ => Err(de::Error::custom("Unknown panel mode.")),
    }
}

fn read_saved<'de, D: Deserializer<'de>>(input: D) -> Result<Option<serde_json::Value>, D::Error> {
    let saved = serde_json::Value::deserialize(input)?;
    if !saved.is_object() || serde_json::to_vec(&saved).map_err(de::Error::custom)?.len() > MAX_SAVED {
        return Err(de::Error::custom("Supply a saved panel object of up to 256 KiB."));
    }
    Ok(Some(saved))
}

fn decode(encoded: &str, budget: usize) -> Option<Vec<u8>> {
    if encoded.is_empty() || encoded.len() > budget.div_ceil(3) * 4 {
        return None;
    }
    STANDARD.decode(encoded).ok().filter(|data| data.len() <= budget)
}

fn read_chunk<'de, D: Deserializer<'de>>(input: D) -> Result<Vec<u8>, D::Error> {
    decode(&String::deserialize(input)?, CHUNK_BYTES).ok_or_else(|| de::Error::custom("Supply a base64 chunk of up to 96 KiB."))
}

// Keep the same names as OTalk Preview. The kit checks the dimensions
// and allocation budget when it decodes a picture for display.
fn valid_png_name(name: &str) -> bool {
    name.len() <= 240
        && name.starts_with("assets/")
        && name.rsplit_once('.').is_some_and(|(_, ext)| ext.eq_ignore_ascii_case("png"))
        && name.split('/').count() <= otalk_package::MAX_DEPTH
        && name.split('/').all(|part| !part.is_empty() && !part.starts_with('.') && !part.ends_with('.') && part.bytes().all(|b| b.is_ascii_alphanumeric() || b"-_.".contains(&b)))
}

fn read_assets<'de, D: Deserializer<'de>>(input: D) -> Result<BTreeMap<String, Vec<u8>>, D::Error> {
    struct Pictures;

    impl<'de> de::Visitor<'de> for Pictures {
        type Value = BTreeMap<String, Vec<u8>>;

        fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
            f.write_str("a map of PNG names to base64 data")
        }

        fn visit_map<M: de::MapAccess<'de>>(self, mut map: M) -> Result<Self::Value, M::Error> {
            let mut files = BTreeMap::<String, Vec<u8>>::new();
            let mut left = ASSET_BYTES;
            while let Some(name) = map.next_key::<String>()? {
                if files.len() >= MAX_ASSETS || !valid_png_name(&name) || files.keys().any(|other| other.eq_ignore_ascii_case(&name)) {
                    return Err(de::Error::custom("Supply up to 16 distinct PNG names in assets/."));
                }
                let data = decode(&map.next_value::<String>()?, left).filter(|bytes| bytes.starts_with(b"\x89PNG\r\n\x1a\n")).ok_or_else(|| de::Error::custom("Supply up to 1 MiB of PNG data."))?;
                left -= data.len();
                files.insert(name, data);
            }
            Ok(files)
        }
    }

    input.deserialize_map(Pictures)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::{Value, json};

    const ID: &str = "0123456789abcdef0123456789abcdef";
    const PIXEL: &str = "iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAQAAAC1HAwCAAAAC0lEQVR42mNk+A8AAQUBAScY42YAAAAASUVORK5CYII=";

    fn read(value: Value) -> Request {
        parse(&value.to_string()).unwrap()
    }

    fn reject(value: Value) {
        assert!(parse(&value.to_string()).is_err());
    }

    #[test]
    fn one_flat_request_has_one_operation_with_its_own_arguments() {
        assert!(matches!(read(json!({"op":"probe"})), Request::Probe));
        let Request::Open { source, mode, assets, saved } = read(json!({"op":"open","source":"screen"})) else { panic!() };
        assert_eq!(source, "screen");
        assert_eq!(mode, Mode::Panel);
        assert!(assets.is_empty() && saved.is_none());
        for (label, expected) in [("panel", Mode::Panel), ("form", Mode::Form), ("approval", Mode::Approval)] {
            let Request::Open { mode, assets, .. } = read(json!({"op":"open","mode":label,"source":"screen","assets":{"assets/a/photo.PNG":PIXEL}})) else { panic!() };
            assert_eq!(mode, expected);
            assert_eq!(assets["assets/a/photo.PNG"], STANDARD.decode(PIXEL).unwrap());
        }
        let Request::Update { panel, source, assets } = read(json!({"op":"update","panel":ID,"source":"changed"})) else { panic!() };
        assert_eq!(panel, ID);
        assert_eq!(source, "changed");
        assert!(assets.is_empty());
        assert!(matches!(read(json!({"op":"next","panel":ID})), Request::Next { wait: false, .. }));
        assert!(matches!(read(json!({"op":"next","panel":ID,"wait":true})), Request::Next { wait: true, .. }));
        assert!(matches!(read(json!({"op":"close","panel":ID})), Request::Close { .. }));
        for invalid in [
            json!(["probe"]),
            json!(["begin", 32]),
            json!({"op":"probe","wait":false}),
            json!({"op":"unknown"}),
            json!({"op":"open","source":"  "}),
            json!({"op":"open","source":"a","mode":"Panel"}),
            json!({"op":"open","source":"a","mode":{"panel":null}}),
            json!({"op":"open","source":"a","panel":ID}),
            json!({"op":"update","panel":ID}),
            json!({"op":"update","panel":ID,"source":"a","mode":"form"}),
            json!({"op":"next","panel":ID,"wait":"yes"}),
            json!({"op":"close","panel":ID,"source":"changed"}),
            json!({"op":"commit","panel":ID}),
        ] {
            reject(invalid);
        }
        for raw in [r#"{"op":"probe","op":"probe"}"#, r#"{"op":"open","source":"a","source":"b"}"#, r#"{"op":"probe"} []"#] {
            assert!(parse(raw).is_err());
        }
    }

    #[test]
    fn limits_count_utf8_bytes_and_include_the_whole_envelope() {
        let text = "é".repeat(MAX_SOURCE / 2);
        let mut full = json!({"op":"open","source":text}).to_string();
        full.push_str(&" ".repeat(MAX_PAYLOAD - full.len()));
        assert!(parse(&full).is_ok());
        full.push(' ');
        assert!(parse(&full).is_err());
        reject(json!({"op":"update","panel":ID,"source":format!("{text}x")}));
        for id in ["", &ID[..31], &format!("{ID}0"), &ID.to_uppercase(), &"g".repeat(32)] {
            reject(json!({"op":"close","panel":id}));
            reject(json!({"op":"update","panel":id,"source":"x"}));
            reject(json!({"op":"commit","upload":id}));
            reject(json!({"op":"chunk","upload":id,"index":0,"data":"AQ=="}));
        }
    }

    #[test]
    fn only_open_accepts_a_bounded_saved_object() {
        let data = json!({"s":"x".repeat(MAX_SAVED - 8)});
        assert_eq!(data.to_string().len(), MAX_SAVED);
        let Request::Open { saved, .. } = read(json!({"op":"open","source":"a","saved":data})) else { panic!() };
        assert_eq!(saved, Some(data));
        for invalid in [Value::Null, json!([]), json!("text"), json!({"s":"x".repeat(MAX_SAVED - 7)})] {
            reject(json!({"op":"open","source":"a","saved":invalid}));
        }
        reject(json!({"op":"update","panel":ID,"source":"a","saved":{}}));
    }

    #[test]
    fn png_budget_counts_distinct_files_and_decoded_bytes() {
        let mut names: BTreeMap<_, _> = (0..MAX_ASSETS).map(|i| (format!("assets/{i}.png"), PIXEL)).collect();
        read(json!({"op":"open","source":"a","assets":names}));
        names.insert("assets/extra.png".to_owned(), PIXEL);
        reject(json!({"op":"open","source":"a","assets":names}));
        for key in ["a.png", "/assets/a.png", "assets/../a.png", "assets//a.png", "assets/.png", "assets/a.jpg", "assets/a/b/c/d/e/f.png", "assets/a\\b.png"] {
            reject(json!({"op":"open","source":"a","assets":{(key):PIXEL}}));
        }
        for data in ["", "!!!", "aGk=", "iVBORw0KGgo"] {
            reject(json!({"op":"update","panel":ID,"source":"a","assets":{"assets/a.png":data}}));
        }
        let duplicate = format!(r#"{{"op":"open","source":"a","assets":{{"assets/a.png":"{PIXEL}","assets/a.png":"{PIXEL}"}}}}"#);
        assert!(parse(&duplicate).is_err());
        reject(json!({"op":"open","source":"a","assets":{"assets/a.png":PIXEL,"assets/A.png":PIXEL}}));
        let mut first = STANDARD.decode(PIXEL).unwrap();
        first.resize(ASSET_BYTES - first.len(), 0);
        let with = |bytes: &[u8]| json!({"op":"open","source":"a","assets":{"assets/first.png":STANDARD.encode(bytes),"assets/second.png":PIXEL}});
        read(with(&first));
        first.push(0);
        reject(with(&first));
    }

    #[test]
    fn chunks_keep_raw_octets_and_fit_the_declared_transport() {
        assert!(matches!(read(json!({"op":"begin","size":MAX_PAYLOAD})), Request::Begin { size: MAX_PAYLOAD }));
        let bytes = vec![0xff; CHUNK_BYTES];
        let Request::Chunk { index, data, .. } = read(json!({"op":"chunk","index":0,"upload":ID,"data":STANDARD.encode(&bytes)})) else { panic!() };
        assert_eq!(index, 0);
        assert_eq!(data, bytes);
        let final_index = (MAX_PAYLOAD - 1) / CHUNK_BYTES;
        let last = |size| json!({"op":"chunk","index":final_index,"upload":ID,"data":STANDARD.encode(vec![0u8; size])});
        let left = MAX_PAYLOAD - final_index * CHUNK_BYTES;
        read(last(left));
        reject(last(left + 1));
        assert!(matches!(read(json!({"op":"commit","upload":ID})), Request::Commit { .. }));
        for size in [0, MAX_PAYLOAD + 1] {
            reject(json!({"op":"begin","size":size}));
        }
        for data in [String::new(), "AA=".to_owned(), STANDARD.encode(vec![0u8; CHUNK_BYTES + 1])] {
            reject(json!({"op":"chunk","upload":ID,"index":0,"data":data}));
        }
        reject(json!({"op":"chunk","upload":ID,"index":usize::MAX,"data":"AQ=="}));
        reject(json!({"op":"chunk","upload":ID,"index":-1,"data":"AQ=="}));
    }
}
