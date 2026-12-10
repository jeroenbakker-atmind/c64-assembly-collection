use crate::{
    encoder::{writer::Writer, Encoder},
    sequence::ResourceId,
};

/// Jump to a byte offset in a resource after the current record finishes.
///
/// The command payload is `resource, offset_lo, offset_hi`; the opcode adds one
/// byte. It is only emitted as the last command of a generated entry record.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct GotoFrame {
    pub resource: ResourceId,
    pub offset: u16,
}

impl Encoder for GotoFrame {
    fn byte_size(&self) -> usize {
        1 + 2
    }

    fn encode<'a>(&self, encoded_data: &'a mut [u8]) -> &'a mut [u8] {
        encoded_data.add(&self.resource).add(&self.offset)
    }
}
