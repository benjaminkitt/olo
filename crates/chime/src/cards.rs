//! The sound cards, as /proc/asound says, and which is the computer's
//! own: what olo-chime plays the chime to as the computer starts, and
//! what Olo Doctor asks before offering it.

use std::path::Path;

/// A sound card.
#[derive(Debug, Clone, PartialEq)]
pub struct Card {
    pub index: u32,
    /// Its id ("sofsoundwire").
    pub id: String,
    pub usb: bool,
    /// Its playback PCMs: device and id ("Speaker (*)", "HDMI 0").
    pub playback: Vec<(u32, String)>,
}

impl Card {
    /// Prefer a named speaker output. A headphone jack or digital
    /// output can appear before the built-in speakers during boot.
    pub fn speakers(&self) -> Option<(u32, String)> {
        let mut fallback = None;
        for pcm in &self.playback {
            let label = pcm.1.trim().to_ascii_uppercase();
            let id = label.strip_suffix("(*)").unwrap_or(&label).trim_end();
            let speaker = id.starts_with("SPEAKER");
            if !speaker {
                if fallback.is_some() || id.is_empty() || id.starts_with("DEEPBUFFER") || id.starts_with("JACK OUT") {
                    continue;
                }
                // A shared Headphone/Speaker PCM can play the chime.
                // Only skip a jack when the name identifies it alone.
                let output = id.strip_suffix(" OUT").or_else(|| id.strip_suffix(" OUTPUT")).unwrap_or(id);
                if matches!(output, "HEADPHONE" | "HEADPHONES" | "HEADSET" | "DIGITAL") || output.ends_with(" DIGITAL") {
                    continue;
                }
            }
            // DP and DP0 name display outputs. HEADPHONE also contains
            // those two letters and can share a PCM with the speakers.
            let dp = id.split(|c: char| !c.is_ascii_alphanumeric()).any(|word| word.strip_prefix("DP").is_some_and(|n| n.bytes().all(|b| b.is_ascii_digit())));
            if dp || ["HDMI", "DISPLAYPORT", "IEC958", "IEC-958", "IEC 958", "S/PDIF", "SPDIF"].iter().any(|&port| id.contains(port)) {
                continue;
            }
            if speaker {
                return Some(pcm.clone());
            }
            fallback = Some(pcm);
        }
        fallback.cloned()
    }
}

/// The sound cards under `root` (its proc/asound), excluding virtual outputs.
pub fn cards(root: &Path) -> Vec<Card> {
    let asound = root.join("proc/asound");
    let list = std::fs::read_to_string(asound.join("cards")).unwrap_or_default();
    list.lines()
        .filter_map(|l| {
            // " 1 [sofsoundwire   ]: sof-soundwire - sof-soundwire"
            let (index, rest) = l.trim_start().split_once(' ')?;
            let index: u32 = index.parse().ok()?;
            let id = rest.trim_start().strip_prefix('[')?.split(']').next()?.trim().to_owned();
            // These ALSA drivers accept playback without sending it
            // to speakers. A boot attempt also silences the login chime.
            let driver = rest.split_once("]:").and_then(|(_, tail)| tail.split_whitespace().next());
            if matches!(driver, Some("Loopback" | "Dummy")) {
                return None;
            }
            let dir = asound.join(format!("card{index}"));
            let mut playback: Vec<(u32, String)> = std::fs::read_dir(&dir)
                .into_iter()
                .flatten()
                .flatten()
                .filter_map(|e| {
                    let name = e.file_name().to_string_lossy().into_owned();
                    let device: u32 = name.strip_prefix("pcm")?.strip_suffix('p')?.parse().ok()?;
                    let info = std::fs::read_to_string(e.path().join("info")).ok()?;
                    let id = info.lines().find_map(|l| l.strip_prefix("id: "))?.trim().to_owned();
                    Some((device, id))
                })
                .collect();
            playback.sort();
            // The card list can identify USB audio even when the card has no usbid file.
            Some(Card { index, id, usb: driver == Some("USB-Audio") || dir.join("usbid").exists(), playback })
        })
        .collect()
}

/// The computer's own sound card: not USB, with speakers (a playback PCM
/// not HDMI's or DisplayPort's).
pub fn built_in(cards: &[Card]) -> Option<Card> {
    cards.iter().find(|c| !c.usb && c.speakers().is_some()).cloned()
}

#[cfg(test)]
#[path = "../../../tools/dev/test_dir.rs"]
mod test_dir;

#[cfg(test)]
mod tests {
    use super::*;

    fn write(root: &Path, path: &str, text: &str) {
        let p = root.join(path);
        std::fs::create_dir_all(p.parent().unwrap()).unwrap();
        std::fs::write(p, text).unwrap();
    }

    #[test]
    fn a_usb_card_without_usbid_cannot_hide_the_laptops_speakers() {
        let dir = test_dir::new("olo-chime-usb-");
        let root = dir.path();
        write(root, "proc/asound/cards", " 0 [Display]: USB-Audio - Studio Display\n 1 [PCH]: HDA-Intel - HDA Intel PCH\n");
        write(root, "proc/asound/card0/pcm0p/info", "id: USB Audio\n");
        write(root, "proc/asound/card1/pcm0p/info", "id: ALC3287 Analog\n");
        assert_eq!(built_in(&cards(root)).unwrap().id, "PCH");
    }

    #[test]
    fn digital_outputs_do_not_take_the_place_of_the_speakers() {
        let dir = test_dir::new("olo-chime-digital-");
        let root = dir.path();
        write(root, "proc/asound/cards", " 0 [Optical]: HDA-Intel - Optical\n 1 [PCH]: HDA-Intel - HDA Intel PCH\n");
        let ports = ["IEC958", "iec-958", "IEC 958", "S/PDIF", "dp-1", "DP0", "hdmi 2", "DisplayPort", "Digital Out", "ALC1220 Digital (*)", "Speaker HDMI", ""];
        for (i, id) in ports.iter().enumerate() {
            write(root, &format!("proc/asound/card0/pcm{i}p/info"), &format!("id: {id}\n"));
        }
        write(root, "proc/asound/card1/pcm0p/info", "id: ALC1220 Digital\n");
        write(root, "proc/asound/card1/pcm1p/info", "id: ALC1220 Spdif\n");
        assert!(built_in(&cards(root)).is_none());

        write(root, "proc/asound/card1/pcm2p/info", "id: HEADPHONE/SPEAKER Analog\n");
        let card = built_in(&cards(root)).unwrap();
        assert_eq!((card.index, card.speakers().unwrap().0), (1, 2));
        write(root, "proc/asound/card1/pcm3p/info", "id: speaker (*)\n");
        assert_eq!(built_in(&cards(root)).unwrap().speakers().unwrap().0, 3);
    }

    #[test]
    fn headphone_jacks_can_appear_before_the_speakers() {
        let dir = test_dir::new("olo-chime-jacks-");
        let root = dir.path();
        write(root, "proc/asound/cards", " 0 [PCH]: HDA-Intel - HDA Intel PCH\n");
        write(root, "proc/asound/card0/pcm0p/info", "id: Headphones (*)\n");
        write(root, "proc/asound/card0/pcm1p/info", "id: Headset Out\n");
        assert!(built_in(&cards(root)).is_none());

        write(root, "proc/asound/card0/pcm2p/info", "id: ALC3287 Analog\n");
        assert_eq!(built_in(&cards(root)).unwrap().speakers().unwrap().0, 2);
    }

    #[test]
    fn virtual_cards_cannot_stand_in_for_laptop_speakers() {
        let dir = test_dir::new("olo-chime-virtual-");
        let root = dir.path();
        let virtuals = " 0 [TestRoute      ]: Loopback - Loopback\n 1 [Dummy          ]: Dummy - Dummy\n";
        write(root, "proc/asound/cards", virtuals);
        write(root, "proc/asound/card0/pcm0p/info", "id: Loopback PCM\n");
        write(root, "proc/asound/card1/pcm0p/info", "id: Dummy PCM\n");
        assert!(built_in(&cards(root)).is_none());

        // The bracketed card ID is configurable. Only the driver
        // field can rule this card out.
        write(root, "proc/asound/cards", &format!("{virtuals} 2 [Loopback       ]: HDA-Intel - HDA Intel PCH\n"));
        write(root, "proc/asound/card2/pcm0p/info", "id: ALC3287 Analog\n");
        assert_eq!(built_in(&cards(root)).unwrap().index, 2);
    }

    /// The ThinkPad P1's cards, as its /proc says: NVIDIA's HDMI only,
    /// the built-in SoundWire one, the Studio Display's over USB.
    #[test]
    fn the_built_in_card_and_its_speakers() {
        let scratch = test_dir::new("olo-chime-cards-");
        let root = scratch.path();
        write(
            root,
            "proc/asound/cards",
            " 0 [NVidia         ]: HDA-Intel - HDA NVidia\n                      HDA NVidia at 0xa8000000 irq 17\n 1 [sofsoundwire   ]: sof-soundwire - sof-soundwire\n                      LENOVO-21UECTO1WW-ThinkPadP1Gen9\n 2 [Display        ]: USB-Audio - Studio Display\n                      Apple Inc. Studio Display\n",
        );
        write(root, "proc/asound/card0/pcm3p/info", "card: 0\ndevice: 3\nid: HDMI 0\n");
        write(root, "proc/asound/card1/pcm0p/info", "card: 1\ndevice: 0\nid: Jack Out (*)\n");
        write(root, "proc/asound/card1/pcm2p/info", "card: 1\ndevice: 2\nid: Speaker (*)\n");
        write(root, "proc/asound/card1/pcm35p/info", "card: 1\ndevice: 35\nid: Deepbuffer Speaker (*)\n");
        write(root, "proc/asound/card1/pcm1c/info", "card: 1\ndevice: 1\nid: Jack In (*)\n");
        write(root, "proc/asound/card2/pcm0p/info", "card: 2\ndevice: 0\nid: USB Audio\n");
        write(root, "proc/asound/card2/usbid", "05ac:1114\n");
        let all = cards(root);
        assert_eq!(all.len(), 3);
        let card = built_in(&all).expect("the built-in card");
        assert_eq!((card.index, card.id.as_str()), (1, "sofsoundwire"));
        assert_eq!(card.speakers(), Some((2, "Speaker (*)".into())));
        // A laptop's HDA card: its analog PCM.
        let hda = Card { index: 0, id: "PCH".into(), usb: false, playback: vec![(0, "ALC3287 Analog".into()), (3, "HDMI 0".into())] };
        assert_eq!(hda.speakers(), Some((0, "ALC3287 Analog".into())));
        // Only a USB card and HDMI: none.
        assert_eq!(built_in(&[all[0].clone(), all[2].clone()]), None);
    }
}
