use serde::Serialize;
use std::io::{Read, Seek, Write};

use crate::mp4box::elst::ElstBox;
use crate::mp4box::*;

#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize)]
pub struct EdtsBox {
    pub elst: Option<ElstBox>,
}

impl EdtsBox {
    pub(crate) fn new() -> EdtsBox {
        Default::default()
    }

    pub fn get_type(&self) -> BoxType {
        BoxType::EdtsBox
    }

    pub fn get_size(&self) -> u64 {
        let mut size = HEADER_SIZE;
        if let Some(ref elst) = self.elst {
            size += elst.box_size();
        }
        size
    }
}

impl Mp4Box for EdtsBox {
    fn box_type(&self) -> BoxType {
        self.get_type()
    }

    fn box_size(&self) -> u64 {
        self.get_size()
    }

    fn to_json(&self) -> Result<String> {
        Ok(serde_json::to_string(&self).unwrap())
    }

    fn summary(&self) -> Result<String> {
        let s = String::new();
        Ok(s)
    }
}

impl<R: Read + Seek> ReadBox<&mut R> for EdtsBox {
    fn read_box(reader: &mut R, size: u64) -> Result<Self> {
        let start = box_start(reader)?;

        // Olo: an edit list can follow padding. Check each child against
        // the remaining bytes, including boxes with a large size header.
        let mut edts = EdtsBox::new();
        let end = start
            .checked_add(size)
            .ok_or(Error::InvalidData("invalid edts size"))?;
        while reader.stream_position()? < end {
            let BoxHeader { name, size } = BoxHeader::read(reader)?;
            let body = reader.stream_position()?;
            if size < HEADER_SIZE || body > end || size - HEADER_SIZE > end - body {
                return Err(Error::InvalidData("invalid box size inside edts"));
            }
            if name == BoxType::ElstBox {
                if edts.elst.is_some() || size < HEADER_SIZE + HEADER_EXT_SIZE + 4 {
                    return Err(Error::InvalidData("duplicate or incomplete edit list"));
                }
                edts.elst = Some(ElstBox::read_box(reader, size)?);
            } else {
                skip_box(reader, size)?;
            }
        }

        Ok(edts)
    }
}

impl<W: Write> WriteBox<&mut W> for EdtsBox {
    fn write_box(&self, writer: &mut W) -> Result<u64> {
        let size = self.box_size();
        BoxHeader::new(self.box_type(), size).write(writer)?;

        if let Some(ref elst) = self.elst {
            elst.write_box(writer)?;
        }

        Ok(size)
    }
}
