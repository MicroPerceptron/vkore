//! The model's conversation format.

use crate::tokenizer::Tokenizer;

/// Text to be continued, with no conversation around it.
pub fn completion(tokenizer: &Tokenizer, text: &str) -> Result<Vec<u32>, String> {
    let mut ids = vec![tokenizer.control("<|startoftext|>")?];
    ids.extend(tokenizer.encode(text)?);
    Ok(ids)
}

/// One system message, if any, and one user message, up to where the model
/// starts to think. The messages cannot contain control tokens.
pub fn chat(tokenizer: &Tokenizer, system: Option<&str>, user: &str) -> Result<Vec<u32>, String> {
    let (start, end) = (
        tokenizer.control("<|im_start|>")?,
        tokenizer.control("<|im_end|>")?,
    );
    let mut ids = vec![tokenizer.control("<|startoftext|>")?];
    for (role, text) in system
        .map(|text| ("system", text))
        .into_iter()
        .chain([("user", user)])
    {
        ids.push(start);
        ids.extend(tokenizer.encode(&format!("{role}\n{text}"))?);
        ids.push(end);
        ids.extend(tokenizer.encode("\n")?);
    }
    ids.push(start);
    ids.extend(tokenizer.encode("assistant\n")?);
    ids.push(tokenizer.control("<think>")?);
    ids.extend(tokenizer.encode("\n")?);
    Ok(ids)
}

/// The ids of the structural tokens a conversation is made of. Message text is
/// encoded as text and cannot produce any of them; they are written here by id.
#[derive(Clone, Copy, Debug)]
pub struct Marks {
    pub bos: u32,
    pub start: u32,
    pub end: u32,
    pub think: u32,
    pub unthink: u32,
    pub tools: u32,
    pub untools: u32,
    pub call: u32,
    pub uncall: u32,
    pub function: u32,
    pub unfunction: u32,
    pub parameter: u32,
    pub unparameter: u32,
    pub response: u32,
    pub unresponse: u32,
    /// The end of a text, which also stops a reply.
    pub text_end: u32,
}

impl Marks {
    pub fn new(tokenizer: &Tokenizer) -> Result<Self, String> {
        let id = |name| tokenizer.control(name);
        Ok(Self {
            bos: id("<|startoftext|>")?,
            start: id("<|im_start|>")?,
            end: id("<|im_end|>")?,
            think: id("<think>")?,
            unthink: id("</think>")?,
            tools: id("<tools>")?,
            untools: id("</tools>")?,
            call: id("<tool_call>")?,
            uncall: id("</tool_call>")?,
            function: id("<function=")?,
            unfunction: id("</function>")?,
            parameter: id("<parameter=")?,
            unparameter: id("</parameter>")?,
            response: id("<tool_response>")?,
            unresponse: id("</tool_response>")?,
            text_end: id("<|endoftext|>")?,
        })
    }

    /// Whether a token stands for structure rather than text.
    pub fn is_call_part(&self, id: u32) -> bool {
        [
            self.call,
            self.uncall,
            self.function,
            self.unfunction,
            self.parameter,
            self.unparameter,
        ]
        .contains(&id)
    }
}

/// A function the model asked to have called. Each argument's value is text,
/// as the model wrote it between its tags.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Call {
    pub name: String,
    pub arguments: Vec<(String, String)>,
}

/// One tool the model may call, as the one-line JSON object the model was
/// trained to read.
#[derive(Clone, Debug)]
pub struct Tool(pub String);

#[derive(Clone, Debug)]
pub enum Turn {
    System(String),
    User(String),
    Assistant {
        text: String,
        calls: Vec<Call>,
    },
    /// What a tool answered.
    Tool(String),
}

/// A conversation up to where the model starts its reply, in the model's own
/// format: tools in the system message, calls and answers as tagged blocks.
/// `think` lets the reply begin with reasoning; without it the model answers
/// directly, which is quicker. The same fragments are tokenized apart as the
/// published template's output is, so they meet at the tags and nowhere else.
pub fn conversation(
    tokenizer: &Tokenizer,
    marks: &Marks,
    turns: &[Turn],
    tools: &[Tool],
    think: bool,
) -> Result<Vec<u32>, String> {
    let text = |ids: &mut Vec<u32>, text: &str| -> Result<(), String> {
        ids.extend(tokenizer.encode(text)?);
        Ok(())
    };
    let mut ids = vec![marks.bos];
    let (system, turns) = match turns.split_first() {
        Some((Turn::System(system), rest)) => (system.as_str(), rest),
        _ => ("", turns),
    };
    if !system.is_empty() || !tools.is_empty() {
        ids.push(marks.start);
        let separator = if system.is_empty() || tools.is_empty() {
            ""
        } else {
            "\n\n"
        };
        text(&mut ids, &format!("system\n{system}{separator}"))?;
        if !tools.is_empty() {
            let lines: Vec<&str> = tools.iter().map(|tool| tool.0.as_str()).collect();
            ids.push(marks.tools);
            text(&mut ids, &format!("\n{}\n", lines.join("\n")))?;
            ids.push(marks.untools);
        }
        ids.push(marks.end);
        text(&mut ids, "\n")?;
    }
    for turn in turns {
        ids.push(marks.start);
        match turn {
            Turn::System(content) => text(&mut ids, &format!("system\n{content}"))?,
            Turn::User(content) => text(&mut ids, &format!("user\n{content}"))?,
            Turn::Assistant { text: reply, calls } => {
                text(&mut ids, "assistant\n")?;
                ids.extend([marks.think, marks.unthink]);
                if !reply.is_empty() {
                    text(&mut ids, reply)?;
                }
                for (at, call) in calls.iter().enumerate() {
                    if at > 0 {
                        text(&mut ids, "\n\n")?;
                    }
                    ids.push(marks.call);
                    text(&mut ids, "\n")?;
                    ids.push(marks.function);
                    text(&mut ids, &format!("{}>\n", call.name))?;
                    for (name, value) in &call.arguments {
                        ids.push(marks.parameter);
                        text(&mut ids, &format!("{name}>\n{value}\n"))?;
                        ids.push(marks.unparameter);
                        text(&mut ids, "\n")?;
                    }
                    ids.push(marks.unfunction);
                    text(&mut ids, "\n")?;
                    ids.push(marks.uncall);
                }
            }
            Turn::Tool(content) => {
                text(&mut ids, "tool\n")?;
                ids.push(marks.response);
                text(&mut ids, &format!("\n{content}\n"))?;
                ids.push(marks.unresponse);
            }
        }
        ids.push(marks.end);
        text(&mut ids, "\n")?;
    }
    ids.push(marks.start);
    text(&mut ids, "assistant\n")?;
    ids.push(marks.think);
    if !think {
        ids.push(marks.unthink);
    }
    Ok(ids)
}
