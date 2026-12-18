//! Collect text and usage from a counted model stream.
use hya_bus::conversion::decode_usage;
use hya_bus::status::STATUS_DATA_LOSS;
use hya_bus::wire::stream::{ModelChunk, model_chunk::Update};
use hya_bus::{AttachmentData, CallError, Packet, TokenUsage};

#[derive(Default)]
pub(super) struct TitleReply {
    pub text: String,
    pub usage: Option<TokenUsage>,
}

impl TitleReply {
    pub(super) fn push(
        &mut self,
        frame: Packet<ModelChunk, AttachmentData>,
    ) -> Result<(), CallError> {
        match frame.message.update.as_ref() {
            Some(Update::TextDelta(text)) => self.text.push_str(text),
            Some(Update::TextBody(reference)) => {
                let bytes = &frame.attachment(reference)?.bytes;
                let text = std::str::from_utf8(bytes).map_err(|_| STATUS_DATA_LOSS)?;
                self.text.push_str(text);
            }
            Some(Update::Usage(usage)) => self.usage = Some(decode_usage(*usage)),
            _ => {}
        }
        Ok(())
    }
}
