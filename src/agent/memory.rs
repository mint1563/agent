use crate::ollama::types::Message;

pub struct ConversationMemory {
    messages: Vec<Message>,
    max_messages: usize,
}

impl ConversationMemory {
    pub fn new(system_prompt: String, max_messages: usize) -> Self {
        Self {
            messages: vec![Message {
                role: "system".to_string(),
                content: system_prompt,
                tool_calls: None,
            }],
            max_messages: max_messages.max(4),
        }
    }

    pub fn from_messages(messages: Vec<Message>, max_messages: usize) -> Self {
        let mut mem = Self {
            messages,
            max_messages: max_messages.max(4),
        };
        mem.compact_if_needed();
        mem
    }

    pub fn push(&mut self, msg: Message) {
        self.messages.push(msg);
        self.compact_if_needed();
    }

    pub fn messages(&self) -> &[Message] {
        &self.messages
    }

    fn compact_if_needed(&mut self) {
        if self.messages.len() <= self.max_messages {
            return;
        }
        let system = self.messages[0].clone();
        let keep_tail = self.max_messages.saturating_sub(1);
        let start = self.messages.len().saturating_sub(keep_tail);
        let mut compacted = Vec::with_capacity(self.max_messages);
        compacted.push(system);
        compacted.extend_from_slice(&self.messages[start..]);
        self.messages = compacted;
    }
}
