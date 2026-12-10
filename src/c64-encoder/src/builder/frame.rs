use c64_colors::colors::Color;

use crate::{
    command::{
        clear_screen_chars::ClearScreenChars, goto::GotoFrame, set_border_color::SetBorderColor,
        set_palette4::SetPalette4, update_chars::UpdateCharsU16Encoded, update_text_mode_screen::UpdateTextModeScreen,
        Command,
    },
    encoder::{writer::Writer, Encoder},
    sequence::ResourceId,
};

pub type Commands = Vec<Command>;

#[derive(Debug, Default, Clone)]
pub struct FrameBuilder {
    pub commands: Commands,
}

impl FrameBuilder {
    pub fn set_palette4(&mut self, palette: [Color; 4]) -> &mut Self {
        self.commands.push(Command::SetPalette4(SetPalette4 { palette }));
        self
    }

    pub fn clear_screen_chars(&mut self, pixel_data: u8) -> &mut Self {
        self.commands.push(Command::ClearScreenChars(ClearScreenChars {
            screen_char: pixel_data,
        }));
        self
    }

    pub fn set_border_color(&mut self, color: Color) -> &mut Self {
        self.commands.push(Command::SetBorderColor(SetBorderColor { color }));
        self
    }

    pub fn update_charmap_u16(&mut self, update_chars: UpdateCharsU16Encoded) -> &mut Self {
        self.commands.push(Command::UpdateCharsU16Encoded(update_chars));
        self
    }
    pub fn update_text_mode_screen(&mut self, update_text_mode_screen: UpdateTextModeScreen) -> &mut Self {
        self.commands
            .push(Command::UpdateTextModeScreen(update_text_mode_screen));
        self
    }

    /// Extend the frame from commands.
    ///
    /// Used when pushing generated commands from a sub-builder to a frame.
    pub fn extend(&mut self, commands: &[Command]) -> &mut Self {
        self.commands.extend_from_slice(commands);
        self
    }

    /// Add the given command at the end of the command list.
    pub fn push(&mut self, command: Command) -> &mut Self {
        self.commands.push(command);
        self
    }

    /// Jump to a byte offset in another resource.
    ///
    /// `GOTO` is only meaningful as the last command of a frame record; the
    /// runtime transfers control as soon as the record's command budget allows.
    pub fn goto(&mut self, resource: ResourceId, offset: u16) -> &mut Self {
        self.commands.push(Command::Goto(GotoFrame { resource, offset }));
        self
    }

    pub fn build(&self) -> Self {
        self.clone()
    }

    /// Size of this frame's standalone record: `u16 command_count` + commands.
    pub fn frame_record_byte_size(&self) -> usize {
        self.byte_size()
    }

    /// Encodes this frame as a standalone record without the demo frame-count header.
    pub fn frame_record_bytes(&self) -> Vec<u8> {
        let mut bytes = vec![0; self.frame_record_byte_size()];
        self.encode(&mut bytes);
        bytes
    }
}

impl Encoder for FrameBuilder {
    fn byte_size(&self) -> usize {
        self.commands.byte_size() + size_of::<u16>()
    }

    fn encode<'a>(&self, encoded_data: &'a mut [u8]) -> &'a mut [u8] {
        let mut encoded_data = encoded_data.add(&(self.commands.len() as u16));
        encoded_data = self.commands.encode(encoded_data);
        encoded_data
    }
}

impl Encoder for Commands {
    fn byte_size(&self) -> usize {
        self.iter().map(Command::byte_size).sum::<usize>()
    }
    fn encode<'a>(&self, encoded_data: &'a mut [u8]) -> &'a mut [u8] {
        let mut encoded_data = encoded_data;
        for command in self {
            encoded_data = command.encode(encoded_data);
        }
        encoded_data
    }
}
