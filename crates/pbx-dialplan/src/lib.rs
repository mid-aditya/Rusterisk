//! Asterisk-compatible dialplan parser and execution engine.
//!
//! This crate implements an AST-like DSL parser for `extensions.conf` compatible
//! syntax, supporting pattern matching, variables, functions, priorities,
//! and control flow constructs like Goto, GotoIf, ExecIf, Gosub, Return.

use std::collections::HashMap;

use thiserror::Error;

/// Errors that can occur during dialplan parsing or execution.
#[derive(Debug, Error)]
pub enum DialplanError {
    #[error("parse error at line {line}: {message}")]
    ParseError { line: usize, message: String },

    #[error("extension not found: {context}/{exten}/{priority}")]
    ExtensionNotFound {
        context: String,
        exten: String,
        priority: u32,
    },

    #[error("invalid priority: {0}")]
    InvalidPriority(String),

    #[error("variable not found: {0}")]
    VariableNotFound(String),

    #[error("function error: {0}")]
    FunctionError(String),

    #[error("execution error: {0}")]
    ExecutionError(String),

    #[error("subroutine stack overflow")]
    StackOverflow,

    #[error("return without gosub")]
    ReturnWithoutGosub,
}

/// A dialplan context containing extensions.
#[derive(Debug, Clone, Default)]
pub struct Context {
    pub name: String,
    pub extensions: HashMap<String, Extension>,
    pub includes: Vec<String>,
}

impl Context {
    pub fn new(name: String) -> Self {
        Self {
            name,
            extensions: HashMap::new(),
            includes: Vec::new(),
        }
    }

    pub fn add_extension(&mut self, exten: String, extension: Extension) {
        self.extensions.insert(exten, extension);
    }
}

/// An extension with multiple priorities.
#[derive(Debug, Clone, Default)]
pub struct Extension {
    pub pattern: String,
    pub priorities: HashMap<u32, Priority>,
}

impl Extension {
    pub fn new(pattern: String) -> Self {
        Self {
            pattern,
            priorities: HashMap::new(),
        }
    }

    pub fn add_priority(&mut self, priority: u32, action: Priority) {
        self.priorities.insert(priority, action);
    }

    pub fn get_priority(&self, priority: u32) -> Option<&Priority> {
        self.priorities.get(&priority)
    }

    pub fn next_priority(&self, current: u32) -> Option<u32> {
        let mut priorities: Vec<u32> = self.priorities.keys().copied().collect();
        priorities.sort();
        priorities.iter().find(|&&p| p > current).copied()
    }
}

/// A single priority action in an extension.
#[derive(Debug, Clone)]
pub enum Priority {
    /// Application execution: `exten => pattern,n,Application(arg1,arg2,...)`
    App(AppCall),

    /// Goto: `exten => pattern,n,Goto(context,exten,priority)`
    Goto(GotoTarget),

    /// GotoIf: `exten => pattern,n,GotoIf(condition?target1:target2)`
    GotoIf(GotoIf),

    /// ExecIf: `exten => pattern,n,ExecIf(condition?app(args))`
    ExecIf(ExecIf),

    /// Gosub: `exten => pattern,n,Gosub(context,exten,priority)`
    Gosub(GotoTarget),

    /// Return from Gosub
    Return,

    /// Set variable: `exten => pattern,n,Set(VAR=value)`
    Set(SetVar),

    /// NoOp: `exten => pattern,n,NoOp(message)`
    NoOp(String),

    /// Hangup: `exten => pattern,n,Hangup(cause)`
    Hangup(Option<u16>),

    /// Answer: `exten => pattern,n,Answer`
    Answer,

    /// Dial: `exten => pattern,n,Dial(tech/dest,timeout,options)`
    Dial(DialArgs),

    /// Wait: `exten => pattern,n,Wait(seconds)`
    Wait(f64),

    /// Playback: `exten => pattern,n,Playback(filename)`
    Playback(String),

    /// Background: `exten => pattern,n,Background(filename)`
    Background(String),

    /// Voicemail: `exten => pattern,n,Voicemail(mailbox)`
    Voicemail(String),

    /// Queue: `exten => pattern,n,Queue(queuename)`
    Queue(String),

    /// AI voice agent: `exten => pattern,n,AI(say=Hello,listen=on,language=en-US,voice=...)`
    Ai(AiArgs),

    /// Other applications (passthrough)
    Other(String),
}

/// Application call with name and arguments.
#[derive(Debug, Clone)]
pub struct AppCall {
    pub name: String,
    pub args: Vec<String>,
}

/// Goto target specification.
#[derive(Debug, Clone)]
pub struct GotoTarget {
    pub context: Option<String>,
    pub exten: String,
    pub priority: PrioritySpec,
}

/// Priority specification (number, label, or special).
#[derive(Debug, Clone)]
pub enum PrioritySpec {
    Number(u32),
    Label(String),
    Next,
    Same,
}

/// GotoIf condition with true/false targets.
#[derive(Debug, Clone)]
pub struct GotoIf {
    pub condition: Expr,
    pub true_target: GotoTarget,
    pub false_target: GotoTarget,
}

/// ExecIf condition with application to execute.
#[derive(Debug, Clone)]
pub struct ExecIf {
    pub condition: Expr,
    pub app: AppCall,
}

/// Set variable assignment.
#[derive(Debug, Clone)]
pub struct SetVar {
    pub name: String,
    pub value: Expr,
}

/// Dial arguments.
#[derive(Debug, Clone)]
pub struct DialArgs {
    pub technology: String,
    pub destination: String,
    pub timeout: Option<u32>,
    pub options: Option<String>,
}

/// Arguments for the `AI(...)` dialplan application.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AiArgs {
    pub greeting: Option<String>,
    pub listen: bool,
    pub language: Option<String>,
    pub voice: Option<String>,
    pub transfer: Option<String>,
    pub transfer_on: Option<String>,
}

impl Default for AiArgs {
    fn default() -> Self {
        Self {
            greeting: None,
            listen: true,
            language: None,
            voice: None,
            transfer: None,
            transfer_on: None,
        }
    }
}

fn parse_ai_args(args: &[String]) -> AiArgs {
    let mut parsed = AiArgs::default();
    for arg in args {
        let arg = arg.trim();
        if arg.is_empty() {
            continue;
        }
        if let Some((key, value)) = arg.split_once('=') {
            let value = value.trim();
            match key.trim().to_ascii_lowercase().as_str() {
                "say" | "greeting" => {
                    if !value.is_empty() {
                        parsed.greeting = Some(value.to_string());
                    }
                }
                "listen" => {
                    parsed.listen = matches!(
                        value.to_ascii_lowercase().as_str(),
                        "on" | "true" | "yes" | "1"
                    );
                }
                "language" | "lang" => {
                    if !value.is_empty() {
                        parsed.language = Some(value.to_string());
                    }
                }
                "voice" => {
                    if !value.is_empty() {
                        parsed.voice = Some(value.to_string());
                    }
                }
                "transfer" | "target" => {
                    if !value.is_empty() {
                        parsed.transfer = Some(value.to_string());
                    }
                }
                "transfer_on" | "transfer-on" | "keyword" => {
                    if !value.is_empty() {
                        parsed.transfer_on = Some(value.to_string());
                    }
                }
                _ if parsed.greeting.is_none() => parsed.greeting = Some(arg.to_string()),
                _ => {}
            }
        } else if parsed.greeting.is_none() {
            parsed.greeting = Some(arg.to_string());
        }
    }
    parsed
}

/// Action produced by executing a dialplan extension.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DialplanAction {
    Dial {
        technology: String,
        destination: String,
        timeout: Option<u32>,
        options: Option<String>,
    },
    Record {
        file: String,
    },
    Answer,
    Playback {
        file: String,
        background: bool,
    },
    Hangup {
        cause: Option<u16>,
    },
    Queue {
        queue: String,
    },
    Voicemail {
        mailbox: String,
    },
    Ai {
        greeting: Option<String>,
        listen: bool,
        language: Option<String>,
        voice: Option<String>,
        transfer: Option<String>,
        transfer_on: Option<String>,
    },
}

/// Outcome of running an extension, including variables after execution.
#[derive(Debug, Clone, Default)]
pub struct CallFlow {
    pub context: String,
    pub exten: String,
    pub actions: Vec<DialplanAction>,
    pub variables: HashMap<String, String>,
}

/// Expression for conditions and variable values.
#[derive(Debug, Clone)]
pub enum Expr {
    Literal(String),
    Variable(String),
    FunctionCall {
        name: String,
        args: Vec<Expr>,
    },
    BinaryOp {
        left: Box<Expr>,
        op: BinaryOp,
        right: Box<Expr>,
    },
    UnaryOp {
        op: UnaryOp,
        expr: Box<Expr>,
    },
}

/// Binary operators for expressions.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BinaryOp {
    Eq,  // =
    Ne,  // !=
    Lt,  // <
    Le,  // <=
    Gt,  // >
    Ge,  // >=
    And, // &
    Or,  // |
    Add, // +
    Sub, // -
    Mul, // *
    Div, // /
    Mod, // %
}

/// Unary operators for expressions.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum UnaryOp {
    Not, // !
    Neg, // -
}

/// The complete dialplan containing all contexts.
#[derive(Debug, Clone, Default)]
pub struct Dialplan {
    pub contexts: HashMap<String, Context>,
}

impl Dialplan {
    pub fn new() -> Self {
        Self {
            contexts: HashMap::new(),
        }
    }

    pub fn add_context(&mut self, context: Context) {
        self.contexts.insert(context.name.clone(), context);
    }

    pub fn get_context(&self, name: &str) -> Option<&Context> {
        self.contexts.get(name)
    }

    pub fn get_context_mut(&mut self, name: &str) -> Option<&mut Context> {
        self.contexts.get_mut(name)
    }
}

/// Priority as written in config: a number or the `n` next marker.
#[derive(Debug, Clone, Copy)]
enum ParsedPriority {
    Number(u32),
    Next,
}

fn resolve_parsed_priority(
    priority: ParsedPriority,
    pattern: &str,
    last_priorities: &HashMap<String, u32>,
) -> u32 {
    match priority {
        ParsedPriority::Number(n) => n,
        ParsedPriority::Next => last_priorities
            .get(pattern)
            .copied()
            .unwrap_or(0)
            .saturating_add(1),
    }
}

fn empty_target() -> GotoTarget {
    GotoTarget {
        context: None,
        exten: String::new(),
        priority: PrioritySpec::Next,
    }
}

fn find_top_level(s: &str, target: char) -> Option<usize> {
    let mut depth = 0i32;
    let mut in_quotes = false;
    for (idx, c) in s.char_indices() {
        match c {
            '"' => in_quotes = !in_quotes,
            '[' if !in_quotes => depth += 1,
            ']' if !in_quotes => depth -= 1,
            c if c == target && !in_quotes && depth == 0 => return Some(idx),
            _ => {}
        }
    }
    None
}

/// Dialplan parser for extensions.conf-like syntax.
pub struct Parser {
    input: String,
    position: usize,
    line: usize,
}

impl Parser {
    pub fn new(input: String) -> Self {
        Self {
            input,
            position: 0,
            line: 1,
        }
    }

    /// Parse the entire dialplan input.
    pub fn parse(&mut self) -> Result<Dialplan, DialplanError> {
        let mut dialplan = Dialplan::new();

        while !self.is_eof() {
            self.skip_whitespace_and_comments();

            if self.is_eof() {
                break;
            }

            // Check for context header [context-name]
            if self.peek() == Some('[') {
                let context = self.parse_context()?;
                dialplan.add_context(context);
            } else {
                // Skip unrecognized lines
                self.skip_line();
            }
        }

        Ok(dialplan)
    }

    fn parse_context(&mut self) -> Result<Context, DialplanError> {
        self.expect('[')?;
        let name = self.parse_identifier()?;
        self.expect(']')?;
        self.skip_line();

        let mut context = Context::new(name);
        let mut last_pattern: Option<String> = None;
        let mut last_priorities: HashMap<String, u32> = HashMap::new();

        while !self.is_eof() {
            self.skip_whitespace_and_comments();

            if self.is_eof() || self.peek() == Some('[') {
                break;
            }

            if self.starts_with("exten") {
                let (pattern, parsed_priority, action) = self.parse_extension_line()?;
                let priority = resolve_parsed_priority(parsed_priority, &pattern, &last_priorities);
                last_priorities.insert(pattern.clone(), priority);
                last_pattern = Some(pattern.clone());
                context
                    .extensions
                    .entry(pattern.clone())
                    .or_insert_with(|| Extension::new(pattern))
                    .add_priority(priority, action);
            } else if self.starts_with("same") {
                if let Some(pattern) = last_pattern.clone() {
                    let (parsed_priority, action) = self.parse_same_line()?;
                    let priority =
                        resolve_parsed_priority(parsed_priority, &pattern, &last_priorities);
                    last_priorities.insert(pattern.clone(), priority);
                    context
                        .extensions
                        .entry(pattern.clone())
                        .or_insert_with(|| Extension::new(pattern))
                        .add_priority(priority, action);
                } else {
                    self.skip_line();
                }
            } else if self.starts_with("include") || self.starts_with("include=>") {
                self.parse_include(&mut context)?;
            } else {
                self.skip_line();
            }
        }

        Ok(context)
    }

    fn parse_extension_line(
        &mut self,
    ) -> Result<(String, ParsedPriority, Priority), DialplanError> {
        // Skip "exten"
        self.consume_while(|c| c.is_alphanumeric() || c == '_');
        self.skip_whitespace();

        // Expect "=>" or "="
        if self.starts_with("=>") {
            self.advance(2);
        } else if self.peek() == Some('=') {
            self.advance(1);
        } else {
            return Err(self.error("expected => or = after exten"));
        }
        self.skip_whitespace();

        // Parse pattern (extension number/pattern)
        let pattern = self.parse_pattern()?;
        self.skip_whitespace();

        // Expect comma
        self.expect(',')?;
        self.skip_whitespace();

        // Parse priority
        let priority = self.parse_priority()?;
        self.skip_whitespace();

        // Expect comma
        self.expect(',')?;
        self.skip_whitespace();

        // Parse application/action
        let action = self.parse_application()?;

        self.skip_line();
        Ok((pattern, priority, action))
    }

    fn parse_same_line(&mut self) -> Result<(ParsedPriority, Priority), DialplanError> {
        self.consume_while(|c| c.is_alphanumeric() || c == '_');
        self.skip_whitespace();

        if self.starts_with("=>") {
            self.advance(2);
        } else if self.peek() == Some('=') {
            self.advance(1);
        } else {
            return Err(self.error("expected => or = after same"));
        }
        self.skip_whitespace();

        let priority = self.parse_priority()?;
        self.skip_whitespace();
        self.expect(',')?;
        self.skip_whitespace();

        let action = self.parse_application()?;
        self.skip_line();
        Ok((priority, action))
    }

    fn parse_pattern(&mut self) -> Result<String, DialplanError> {
        let start = self.position;
        while !self.is_eof() {
            let c = self.peek().unwrap();
            if c == ',' || c.is_whitespace() {
                break;
            }
            self.advance(1);
        }
        let pattern = self.input[start..self.position].to_string();
        if pattern.is_empty() {
            return Err(self.error("empty pattern"));
        }
        Ok(pattern)
    }

    fn parse_priority(&mut self) -> Result<ParsedPriority, DialplanError> {
        if matches!(self.peek(), Some('n') | Some('N')) {
            // "n" means next priority - resolved when the extension line is stored
            self.advance(1);
            return Ok(ParsedPriority::Next);
        }

        // Parse number
        let start = self.position;
        while !self.is_eof() && self.peek().unwrap().is_ascii_digit() {
            self.advance(1);
        }
        let num_str = &self.input[start..self.position];
        num_str
            .parse()
            .map(ParsedPriority::Number)
            .map_err(|_| self.error("invalid priority number"))
    }

    fn parse_application(&mut self) -> Result<Priority, DialplanError> {
        // Parse application name
        let start = self.position;
        while !self.is_eof() {
            let c = self.peek().unwrap();
            if c == '(' || c == ',' || c.is_whitespace() {
                break;
            }
            self.advance(1);
        }
        let name = self.input[start..self.position].to_string();
        self.skip_whitespace();

        // Parse arguments if present
        if self.peek() == Some('(') {
            self.advance(1); // skip '('
            if name.eq_ignore_ascii_case("GOTOIF") {
                let raw = self.parse_raw_paren()?;
                return Ok(self.make_gotoif(&raw));
            }
            if name.eq_ignore_ascii_case("EXECIF") {
                let raw = self.parse_raw_paren()?;
                return Ok(self.make_execif(&raw));
            }
            let args = self.parse_args()?;
            self.expect(')')?;

            // Handle special applications
            return Ok(self.make_priority_app(name, args));
        }

        // No arguments
        Ok(self.make_priority_app(name, vec![]))
    }

    fn parse_raw_paren(&mut self) -> Result<String, DialplanError> {
        let mut out = String::new();
        let mut depth = 0usize;
        let mut in_quotes = false;
        while !self.is_eof() {
            let c = self.peek().unwrap();
            match c {
                '(' if !in_quotes => depth += 1,
                ')' if !in_quotes => {
                    if depth == 0 {
                        self.advance(1);
                        return Ok(out);
                    }
                    depth -= 1;
                }
                '"' => in_quotes = !in_quotes,
                _ => {}
            }
            out.push(c);
            self.advance(1);
        }
        Err(self.error("unterminated argument list"))
    }

    fn parse_args(&mut self) -> Result<Vec<String>, DialplanError> {
        let mut args = Vec::new();
        let mut current = String::new();
        let mut depth = 0;
        let mut in_quotes = false;

        while !self.is_eof() {
            let c = self.peek().unwrap();
            match c {
                '(' if !in_quotes => depth += 1,
                ')' if !in_quotes => {
                    if depth == 0 {
                        break;
                    }
                    depth -= 1;
                }
                '"' => in_quotes = !in_quotes,
                ',' if depth == 0 && !in_quotes => {
                    args.push(current.trim().to_string());
                    current.clear();
                    self.advance(1);
                    continue;
                }
                _ => {}
            }
            current.push(c);
            self.advance(1);
        }

        if !current.is_empty() {
            args.push(current.trim().to_string());
        }

        Ok(args)
    }

    fn make_priority_app(&self, name: String, args: Vec<String>) -> Priority {
        let upper_name = name.to_uppercase();

        match upper_name.as_str() {
            "GOTO" => {
                if args.len() >= 3 {
                    Priority::Goto(GotoTarget {
                        context: if args[0].is_empty() {
                            None
                        } else {
                            Some(args[0].clone())
                        },
                        exten: args[1].clone(),
                        priority: self.parse_priority_spec(&args[2]),
                    })
                } else if args.len() == 2 {
                    Priority::Goto(GotoTarget {
                        context: None,
                        exten: args[0].clone(),
                        priority: self.parse_priority_spec(&args[1]),
                    })
                } else if args.len() == 1 {
                    Priority::Goto(GotoTarget {
                        context: None,
                        exten: args[0].clone(),
                        priority: PrioritySpec::Next,
                    })
                } else {
                    Priority::App(AppCall { name, args })
                }
            }
            "GOTOIF" => {
                if args.len() >= 1 {
                    let condition = self.parse_condition(&args[0]);
                    let true_target = if args.len() > 1 {
                        self.parse_goto_target(&args[1])
                    } else {
                        GotoTarget {
                            context: None,
                            exten: "".to_string(),
                            priority: PrioritySpec::Next,
                        }
                    };
                    let false_target = if args.len() > 2 {
                        self.parse_goto_target(&args[2])
                    } else {
                        GotoTarget {
                            context: None,
                            exten: "".to_string(),
                            priority: PrioritySpec::Next,
                        }
                    };
                    Priority::GotoIf(GotoIf {
                        condition,
                        true_target,
                        false_target,
                    })
                } else {
                    Priority::App(AppCall { name, args })
                }
            }
            "EXECIF" => {
                if args.len() >= 2 {
                    let condition = self.parse_condition(&args[0]);
                    let app = self.parse_app_call(&args[1]);
                    Priority::ExecIf(ExecIf { condition, app })
                } else {
                    Priority::App(AppCall { name, args })
                }
            }
            "GOSUB" => {
                if args.len() >= 3 {
                    Priority::Gosub(GotoTarget {
                        context: if args[0].is_empty() {
                            None
                        } else {
                            Some(args[0].clone())
                        },
                        exten: args[1].clone(),
                        priority: self.parse_priority_spec(&args[2]),
                    })
                } else if args.len() == 2 {
                    Priority::Gosub(GotoTarget {
                        context: None,
                        exten: args[0].clone(),
                        priority: self.parse_priority_spec(&args[1]),
                    })
                } else if args.len() == 1 {
                    Priority::Gosub(GotoTarget {
                        context: None,
                        exten: args[0].clone(),
                        priority: PrioritySpec::Next,
                    })
                } else {
                    Priority::App(AppCall { name, args })
                }
            }
            "RETURN" => Priority::Return,
            "SET" => {
                if args.len() >= 1 && args[0].contains('=') {
                    let parts: Vec<&str> = args[0].splitn(2, '=').collect();
                    Priority::Set(SetVar {
                        name: parts[0].trim().to_string(),
                        value: Expr::Literal(parts[1].trim().to_string()),
                    })
                } else {
                    Priority::App(AppCall { name, args })
                }
            }
            "NOOP" => Priority::NoOp(args.join(",")),
            "HANGUP" => Priority::Hangup(args.first().and_then(|s| s.parse().ok())),
            "ANSWER" => Priority::Answer,
            "DIAL" => {
                if args.len() >= 1 {
                    let parts: Vec<&str> = args[0].splitn(2, '/').collect();
                    Priority::Dial(DialArgs {
                        technology: parts[0].to_string(),
                        destination: parts.get(1).map(|s| s.to_string()).unwrap_or_default(),
                        timeout: args.get(1).and_then(|s| s.parse().ok()),
                        options: args.get(2).map(|s| s.to_string()),
                    })
                } else {
                    Priority::App(AppCall { name, args })
                }
            }
            "WAIT" => Priority::Wait(args.first().and_then(|s| s.parse().ok()).unwrap_or(1.0)),
            "PLAYBACK" => Priority::Playback(args.join(",")),
            "BACKGROUND" => Priority::Background(args.join(",")),
            "VOICEMAIL" => Priority::Voicemail(args.join(",")),
            "QUEUE" => Priority::Queue(args.join(",")),
            "AI" | "VOICEAI" => Priority::Ai(parse_ai_args(&args)),
            _ => Priority::App(AppCall { name, args }),
        }
    }

    fn make_gotoif(&self, raw: &str) -> Priority {
        let raw = raw.trim();
        let Some(q) = find_top_level(raw, '?') else {
            return Priority::GotoIf(GotoIf {
                condition: Expr::Literal(raw.to_string()),
                true_target: empty_target(),
                false_target: empty_target(),
            });
        };
        let condition = raw[..q].trim().to_string();
        let branches = raw[q + 1..].trim();
        let (true_text, false_text) = match find_top_level(branches, ':') {
            Some(idx) => (branches[..idx].trim(), branches[idx + 1..].trim()),
            None => (branches, ""),
        };
        let true_target = if true_text.is_empty() {
            empty_target()
        } else {
            self.parse_goto_target(true_text)
        };
        let false_target = if false_text.is_empty() {
            empty_target()
        } else {
            self.parse_goto_target(false_text)
        };
        Priority::GotoIf(GotoIf {
            condition: Expr::Literal(condition),
            true_target,
            false_target,
        })
    }

    fn make_execif(&self, raw: &str) -> Priority {
        let raw = raw.trim();
        let Some(q) = find_top_level(raw, '?') else {
            return Priority::App(AppCall {
                name: "ExecIf".to_string(),
                args: vec![raw.to_string()],
            });
        };
        let condition = raw[..q].trim().to_string();
        let app = self.parse_app_call(raw[q + 1..].trim());
        Priority::ExecIf(ExecIf {
            condition: Expr::Literal(condition),
            app,
        })
    }

    fn parse_priority_spec(&self, s: &str) -> PrioritySpec {
        let s = s.trim();
        if s.is_empty() || s.to_lowercase() == "next" {
            PrioritySpec::Next
        } else if s.to_lowercase() == "same" {
            PrioritySpec::Same
        } else if let Ok(n) = s.parse::<u32>() {
            PrioritySpec::Number(n)
        } else {
            PrioritySpec::Label(s.to_string())
        }
    }

    fn parse_goto_target(&self, s: &str) -> GotoTarget {
        let parts: Vec<&str> = s.split(',').collect();
        match parts.len() {
            3 => GotoTarget {
                context: if parts[0].is_empty() {
                    None
                } else {
                    Some(parts[0].trim().to_string())
                },
                exten: parts[1].trim().to_string(),
                priority: self.parse_priority_spec(parts[2].trim()),
            },
            2 => GotoTarget {
                context: None,
                exten: parts[0].trim().to_string(),
                priority: self.parse_priority_spec(parts[1].trim()),
            },
            1 => GotoTarget {
                context: None,
                exten: parts[0].trim().to_string(),
                priority: PrioritySpec::Next,
            },
            _ => GotoTarget {
                context: None,
                exten: "".to_string(),
                priority: PrioritySpec::Next,
            },
        }
    }

    fn parse_condition(&self, s: &str) -> Expr {
        // Simple condition parsing - for now just treat as literal
        // Full expression parsing would be more complex
        Expr::Literal(s.trim().to_string())
    }

    fn parse_app_call(&self, s: &str) -> AppCall {
        if let Some(paren) = s.find('(') {
            let name = s[..paren].trim().to_string();
            let args_str = &s[paren + 1..s.len().saturating_sub(1)];
            let args = args_str.split(',').map(|a| a.trim().to_string()).collect();
            AppCall { name, args }
        } else {
            AppCall {
                name: s.trim().to_string(),
                args: vec![],
            }
        }
    }

    fn parse_include(&mut self, context: &mut Context) -> Result<(), DialplanError> {
        self.consume_while(|c| c.is_alphanumeric() || c == '_');
        self.skip_whitespace();
        if self.starts_with("=>") {
            self.advance(2);
        } else if self.peek() == Some('=') {
            self.advance(1);
        }
        self.skip_whitespace();
        let included = self.parse_identifier()?;
        context.includes.push(included);
        self.skip_line();
        Ok(())
    }

    fn parse_identifier(&mut self) -> Result<String, DialplanError> {
        self.skip_whitespace();
        let start = self.position;
        while !self.is_eof() {
            let c = self.peek().unwrap();
            if c.is_alphanumeric() || c == '_' || c == '-' || c == '.' {
                self.advance(1);
            } else {
                break;
            }
        }
        let ident = self.input[start..self.position].to_string();
        if ident.is_empty() {
            return Err(self.error("expected identifier"));
        }
        Ok(ident)
    }

    fn skip_whitespace_and_comments(&mut self) {
        while !self.is_eof() {
            let c = self.peek().unwrap();
            if c == ';' {
                self.skip_line();
            } else if c.is_whitespace() {
                if c == '\n' {
                    self.line += 1;
                }
                self.advance(1);
            } else {
                break;
            }
        }
    }

    fn skip_line(&mut self) {
        while !self.is_eof() && self.peek() != Some('\n') {
            self.advance(1);
        }
        if !self.is_eof() {
            self.advance(1); // skip newline
            self.line += 1;
        }
    }

    fn peek(&self) -> Option<char> {
        self.input.chars().nth(self.position)
    }

    fn advance(&mut self, n: usize) {
        for _ in 0..n {
            if self.position < self.input.len() {
                if self.input.as_bytes()[self.position] == b'\n' {
                    self.line += 1;
                }
                self.position += 1;
            }
        }
    }

    fn expect(&mut self, c: char) -> Result<(), DialplanError> {
        if self.peek() == Some(c) {
            self.advance(1);
            Ok(())
        } else {
            Err(self.error(&format!("expected '{}'", c)))
        }
    }

    fn starts_with(&self, s: &str) -> bool {
        self.input[self.position..].starts_with(s)
    }

    fn consume_while<F: Fn(char) -> bool>(&mut self, f: F) {
        while !self.is_eof() && f(self.peek().unwrap()) {
            self.advance(1);
        }
    }

    fn skip_whitespace(&mut self) {
        while !self.is_eof() && self.peek().unwrap().is_whitespace() {
            if self.peek() == Some('\n') {
                self.line += 1;
            }
            self.advance(1);
        }
    }

    fn is_eof(&self) -> bool {
        self.position >= self.input.len()
    }

    fn error(&self, message: &str) -> DialplanError {
        DialplanError::ParseError {
            line: self.line,
            message: message.to_string(),
        }
    }
}

/// Dialplan execution engine.
pub struct DialplanEngine {
    dialplan: Dialplan,
    variables: HashMap<String, String>,
    gosub_stack: Vec<GosubFrame>,
}

#[derive(Debug, Clone)]
struct GosubFrame {
    context: String,
    exten: String,
    priority: u32,
    return_context: String,
    return_exten: String,
    return_priority: u32,
}

impl DialplanEngine {
    pub fn new(dialplan: Dialplan) -> Self {
        Self {
            dialplan,
            variables: HashMap::new(),
            gosub_stack: Vec::new(),
        }
    }

    /// Seed a channel/global variable before executing an extension.
    pub fn set_variable(&mut self, name: impl Into<String>, value: impl Into<String>) {
        self.variables.insert(name.into(), value.into());
    }

    /// Execute an extension from its first priority and collect the actions.
    pub fn run(&mut self, context: &str, exten: &str) -> Result<CallFlow, DialplanError> {
        let mut actions = Vec::new();
        self.execute_into(context, exten, 1, &mut actions)?;
        Ok(CallFlow {
            context: context.to_string(),
            exten: exten.to_string(),
            actions,
            variables: self.variables.clone(),
        })
    }

    pub fn execute(
        &mut self,
        context: &str,
        exten: &str,
        priority: u32,
    ) -> Result<(), DialplanError> {
        let mut actions = Vec::new();
        self.execute_into(context, exten, priority, &mut actions)
    }

    fn execute_into(
        &mut self,
        context: &str,
        exten: &str,
        priority: u32,
        actions: &mut Vec<DialplanAction>,
    ) -> Result<(), DialplanError> {
        let mut current_context = context.to_string();
        let mut current_exten = exten.to_string();
        let mut current_priority = priority;

        loop {
            let ctx = self.dialplan.get_context(&current_context).ok_or_else(|| {
                DialplanError::ExtensionNotFound {
                    context: current_context.clone(),
                    exten: current_exten.clone(),
                    priority: current_priority,
                }
            })?;

            // Find matching extension (handle patterns)
            let matched_exten = self.find_matching_extension(ctx, &current_exten)?;
            let ext = ctx.extensions.get(&matched_exten).ok_or_else(|| {
                DialplanError::ExtensionNotFound {
                    context: current_context.clone(),
                    exten: current_exten.clone(),
                    priority: current_priority,
                }
            })?;

            let action = ext
                .get_priority(current_priority)
                .ok_or_else(|| DialplanError::ExtensionNotFound {
                    context: current_context.clone(),
                    exten: current_exten.clone(),
                    priority: current_priority,
                })?
                .clone();

            // Extract next priority before calling execute_action to avoid borrow issues
            let next_priority = ext.next_priority(current_priority);

            // Execute the action
            let result = self.execute_action(
                &action,
                &current_context,
                &current_exten,
                current_priority,
                actions,
            )?;

            match result {
                ExecutionResult::Continue => {
                    if let Some(next) = next_priority {
                        current_priority = next;
                    } else {
                        break;
                    }
                }
                ExecutionResult::Goto(target) => {
                    if target.exten.is_empty() {
                        if let Some(next) = next_priority {
                            current_priority = next;
                            continue;
                        }
                        break;
                    }
                    let new_context = target.context.unwrap_or_else(|| current_context.clone());
                    current_context = new_context;
                    let ctx = self.dialplan.get_context(&current_context).ok_or_else(|| {
                        DialplanError::ExtensionNotFound {
                            context: current_context.clone(),
                            exten: target.exten.clone(),
                            priority: current_priority,
                        }
                    })?;
                    let matched = self.find_matching_extension(ctx, &target.exten)?;
                    let ext = ctx.extensions.get(&matched).ok_or_else(|| {
                        DialplanError::ExtensionNotFound {
                            context: current_context.clone(),
                            exten: target.exten.clone(),
                            priority: current_priority,
                        }
                    })?;
                    current_exten = target.exten;
                    current_priority = match target.priority {
                        PrioritySpec::Next => {
                            ext.priorities.keys().copied().min().ok_or_else(|| {
                                DialplanError::InvalidPriority("no priorities".into())
                            })?
                        }
                        spec => self.resolve_priority(spec, current_priority, ext)?,
                    };
                }
                ExecutionResult::Gosub(frame) => {
                    let context = frame.context.clone();
                    let exten = frame.exten.clone();
                    let priority = frame.priority;
                    self.gosub_stack.push(frame);
                    current_context = context;
                    current_exten = exten;
                    current_priority = priority;
                }
                ExecutionResult::Return => {
                    let frame = self
                        .gosub_stack
                        .pop()
                        .ok_or(DialplanError::ReturnWithoutGosub)?;
                    current_context = frame.return_context;
                    current_exten = frame.return_exten;
                    current_priority = frame.return_priority;
                }
                ExecutionResult::Hangup => break,
            }
        }

        Ok(())
    }

    fn find_matching_extension(&self, ctx: &Context, exten: &str) -> Result<String, DialplanError> {
        if ctx.extensions.contains_key(exten) {
            return Ok(exten.to_string());
        }

        let mut matches: Vec<(&String, usize)> = ctx
            .extensions
            .keys()
            .filter(|pattern| self.match_pattern(pattern, exten))
            .map(|pattern| (pattern, pattern_specificity(pattern)))
            .collect();
        matches.sort_by(|a, b| {
            b.1.cmp(&a.1)
                .then_with(|| b.0.len().cmp(&a.0.len()))
                .then_with(|| a.0.cmp(b.0))
        });

        matches
            .first()
            .map(|(pattern, _)| (*pattern).clone())
            .ok_or_else(|| DialplanError::ExtensionNotFound {
                context: ctx.name.clone(),
                exten: exten.to_string(),
                priority: 1,
            })
    }

    fn match_pattern(&self, pattern: &str, exten: &str) -> bool {
        let Some(body) = pattern.strip_prefix('_') else {
            return pattern == exten;
        };
        let pat: Vec<char> = body.chars().collect();
        let ext: Vec<char> = exten.chars().collect();
        match_pattern_chars(&pat, &ext)
    }

    fn resolve_priority(
        &self,
        spec: PrioritySpec,
        current: u32,
        ext: &Extension,
    ) -> Result<u32, DialplanError> {
        match spec {
            PrioritySpec::Number(n) => Ok(n),
            PrioritySpec::Next => ext
                .next_priority(current)
                .ok_or_else(|| DialplanError::InvalidPriority("no next priority".to_string())),
            PrioritySpec::Same => Ok(current),
            PrioritySpec::Label(_) => Ok(current),
        }
    }

    fn substitute(&self, text: &str, context: &str, exten: &str) -> String {
        let mut out = String::with_capacity(text.len());
        let mut rest = text;
        while let Some(start) = rest.find("${") {
            out.push_str(&rest[..start]);
            let after = &rest[start + 2..];
            let Some(end) = after.find('}') else {
                out.push_str(&rest[start..]);
                return out;
            };
            let key = after[..end].trim();
            let value = match key.to_ascii_uppercase().as_str() {
                "EXTEN" => exten.to_string(),
                "CONTEXT" => context.to_string(),
                _ => self.variables.get(key).cloned().unwrap_or_default(),
            };
            out.push_str(&value);
            rest = &after[end + 1..];
        }
        out.push_str(rest);
        out
    }

    fn substitute_target(&self, target: &GotoTarget, context: &str, exten: &str) -> GotoTarget {
        GotoTarget {
            context: target
                .context
                .as_ref()
                .map(|value| self.substitute(value, context, exten)),
            exten: self.substitute(&target.exten, context, exten),
            priority: match &target.priority {
                PrioritySpec::Label(label) => {
                    PrioritySpec::Label(self.substitute(label, context, exten))
                }
                other => other.clone(),
            },
        }
    }

    fn dispatch_app(
        &mut self,
        app: &AppCall,
        context: &str,
        exten: &str,
        actions: &mut Vec<DialplanAction>,
    ) {
        match app.name.to_ascii_uppercase().as_str() {
            "RECORD" => {
                if let Some(file) = app.args.first() {
                    let file = self.substitute(file, context, exten);
                    if !file.is_empty() {
                        actions.push(DialplanAction::Record { file });
                    }
                } else {
                    tracing::debug!(app = %app.name, "Record without file");
                }
            }
            _ => {
                tracing::debug!(app = %app.name, args = ?app.args, "Executing app");
            }
        }
    }

    fn execute_action(
        &mut self,
        action: &Priority,
        context: &str,
        exten: &str,
        priority: u32,
        actions: &mut Vec<DialplanAction>,
    ) -> Result<ExecutionResult, DialplanError> {
        match action {
            Priority::App(app) => {
                self.dispatch_app(app, context, exten, actions);
                Ok(ExecutionResult::Continue)
            }
            Priority::Goto(target) => Ok(ExecutionResult::Goto(
                self.substitute_target(target, context, exten),
            )),
            Priority::GotoIf(goto_if) => {
                let cond = self.eval_condition(&goto_if.condition, context, exten)?;
                let target = if cond {
                    &goto_if.true_target
                } else {
                    &goto_if.false_target
                };
                Ok(ExecutionResult::Goto(
                    self.substitute_target(target, context, exten),
                ))
            }
            Priority::ExecIf(exec_if) => {
                if self.eval_condition(&exec_if.condition, context, exten)? {
                    let app = AppCall {
                        name: exec_if.app.name.clone(),
                        args: exec_if
                            .app
                            .args
                            .iter()
                            .map(|arg| self.substitute(arg, context, exten))
                            .collect(),
                    };
                    self.dispatch_app(&app, context, exten, actions);
                }
                Ok(ExecutionResult::Continue)
            }
            Priority::Gosub(target) => {
                let target = self.substitute_target(target, context, exten);
                let frame = GosubFrame {
                    context: target
                        .context
                        .clone()
                        .unwrap_or_else(|| context.to_string()),
                    exten: target.exten.clone(),
                    priority: match target.priority {
                        PrioritySpec::Number(n) => n,
                        _ => 1,
                    },
                    return_context: context.to_string(),
                    return_exten: exten.to_string(),
                    return_priority: priority + 1,
                };
                Ok(ExecutionResult::Gosub(frame))
            }
            Priority::Return => Ok(ExecutionResult::Return),
            Priority::Set(set_var) => {
                let value = self.eval_expr(&set_var.value, context, exten)?;
                self.variables.insert(set_var.name.clone(), value);
                Ok(ExecutionResult::Continue)
            }
            Priority::NoOp(msg) => {
                tracing::debug!(message = %self.substitute(msg, context, exten), "NoOp");
                Ok(ExecutionResult::Continue)
            }
            Priority::Hangup(cause) => {
                actions.push(DialplanAction::Hangup { cause: *cause });
                Ok(ExecutionResult::Hangup)
            }
            Priority::Answer => {
                actions.push(DialplanAction::Answer);
                Ok(ExecutionResult::Continue)
            }
            Priority::Dial(args) => {
                let technology = self.substitute(&args.technology, context, exten);
                let destination = self.substitute(&args.destination, context, exten);
                let options = args
                    .options
                    .as_ref()
                    .map(|value| self.substitute(value, context, exten));
                actions.push(DialplanAction::Dial {
                    technology,
                    destination,
                    timeout: args.timeout,
                    options,
                });
                Ok(ExecutionResult::Continue)
            }
            Priority::Wait(secs) => {
                tracing::debug!(seconds = %secs, "Wait");
                Ok(ExecutionResult::Continue)
            }
            Priority::Playback(file) => {
                let file = self.substitute(file, context, exten);
                actions.push(DialplanAction::Playback {
                    file,
                    background: false,
                });
                Ok(ExecutionResult::Continue)
            }
            Priority::Background(file) => {
                let file = self.substitute(file, context, exten);
                actions.push(DialplanAction::Playback {
                    file,
                    background: true,
                });
                Ok(ExecutionResult::Continue)
            }
            Priority::Voicemail(mailbox) => {
                let mailbox = self.substitute(mailbox, context, exten);
                actions.push(DialplanAction::Voicemail { mailbox });
                Ok(ExecutionResult::Continue)
            }
            Priority::Queue(queue) => {
                let queue = self.substitute(queue, context, exten);
                actions.push(DialplanAction::Queue { queue });
                Ok(ExecutionResult::Continue)
            }
            Priority::Ai(args) => {
                let substitution = |value: &Option<String>| {
                    value
                        .as_ref()
                        .map(|value| self.substitute(value, context, exten))
                        .filter(|value| !value.is_empty())
                };
                actions.push(DialplanAction::Ai {
                    greeting: substitution(&args.greeting),
                    listen: args.listen,
                    language: substitution(&args.language),
                    voice: substitution(&args.voice),
                    transfer: substitution(&args.transfer),
                    transfer_on: substitution(&args.transfer_on),
                });
                Ok(ExecutionResult::Continue)
            }
            Priority::Other(s) => {
                tracing::debug!(action = %s, "Other action");
                Ok(ExecutionResult::Continue)
            }
        }
    }

    fn eval_condition(
        &self,
        expr: &Expr,
        context: &str,
        exten: &str,
    ) -> Result<bool, DialplanError> {
        match expr {
            Expr::Literal(text) => Ok(self.eval_condition_text(text, context, exten)),
            Expr::Variable(name) => {
                Ok(self.variables.get(name).map(|v| truthy(v)).unwrap_or(false))
            }
            _ => Ok(false),
        }
    }

    fn eval_condition_text(&self, text: &str, context: &str, exten: &str) -> bool {
        let substituted = self.substitute(text.trim(), context, exten);
        let inner = substituted
            .strip_prefix("$[")
            .and_then(|value| value.strip_suffix(']'))
            .unwrap_or(&substituted);
        for op in ["!=", ">=", "<=", "=", ">", "<"] {
            if let Some(idx) = inner.find(op) {
                let left = clean_value(&inner[..idx]);
                let right = clean_value(&inner[idx + op.len()..]);
                let numeric = || (left.parse::<i64>().ok(), right.parse::<i64>().ok());
                return match op {
                    "=" => left == right,
                    "!=" => left != right,
                    ">" => match numeric() {
                        (Some(a), Some(b)) => a > b,
                        _ => left > right,
                    },
                    "<" => match numeric() {
                        (Some(a), Some(b)) => a < b,
                        _ => left < right,
                    },
                    ">=" => match numeric() {
                        (Some(a), Some(b)) => a >= b,
                        _ => left >= right,
                    },
                    "<=" => match numeric() {
                        (Some(a), Some(b)) => a <= b,
                        _ => left <= right,
                    },
                    _ => false,
                };
            }
        }
        truthy(inner)
    }

    fn eval_expr(&self, expr: &Expr, context: &str, exten: &str) -> Result<String, DialplanError> {
        match expr {
            Expr::Literal(text) => Ok(clean_value(&self.substitute(text, context, exten))),
            Expr::Variable(name) => Ok(self.variables.get(name).cloned().unwrap_or_default()),
            Expr::FunctionCall { name, .. } => match name.to_uppercase().as_str() {
                "CALLERID" => Ok(self
                    .variables
                    .get("CALLERID")
                    .or_else(|| self.variables.get("CALLERID(num)"))
                    .cloned()
                    .unwrap_or_else(|| "Unknown".to_string())),
                "CHANNEL" => Ok(self
                    .variables
                    .get("CHANNEL")
                    .cloned()
                    .unwrap_or_else(|| "SIP/unknown".to_string())),
                "STRFTIME" => Ok(chrono::Utc::now().format("%Y-%m-%d %H:%M:%S").to_string()),
                _ => Ok(String::new()),
            },
            _ => Ok(String::new()),
        }
    }
}

fn truthy(value: &str) -> bool {
    !value.is_empty() && value != "0" && !value.eq_ignore_ascii_case("false")
}

fn clean_value(value: &str) -> String {
    let trimmed = value.trim();
    if trimmed.len() >= 2
        && ((trimmed.starts_with('"') && trimmed.ends_with('"'))
            || (trimmed.starts_with('\'') && trimmed.ends_with('\'')))
    {
        trimmed[1..trimmed.len() - 1].to_string()
    } else {
        trimmed.to_string()
    }
}

fn pattern_specificity(pattern: &str) -> usize {
    pattern
        .strip_prefix('_')
        .unwrap_or(pattern)
        .chars()
        .map(|c| match c {
            '.' => 0,
            'X' => 1,
            'Z' | 'N' => 2,
            '[' | ']' => 1,
            _ => 3,
        })
        .sum()
}

fn match_pattern_chars(pat: &[char], ext: &[char]) -> bool {
    let Some((&first, rest)) = pat.split_first() else {
        return ext.is_empty();
    };
    match first {
        '.' => {
            if ext.is_empty() {
                return false;
            }
            (1..=ext.len()).any(|take| match_pattern_chars(rest, &ext[take..]))
        }
        'X' => !ext.is_empty() && ext[0].is_ascii_digit() && match_pattern_chars(rest, &ext[1..]),
        'Z' => {
            !ext.is_empty() && matches!(ext[0], '1'..='9') && match_pattern_chars(rest, &ext[1..])
        }
        'N' => {
            !ext.is_empty() && matches!(ext[0], '2'..='9') && match_pattern_chars(rest, &ext[1..])
        }
        '[' => {
            let Some(close) = pat.iter().skip(1).position(|&c| c == ']').map(|i| i + 1) else {
                return false;
            };
            if ext.is_empty() {
                return false;
            }
            let set = &pat[1..close];
            let (negate, spec) = match set.first() {
                Some('!') => (true, &set[1..]),
                _ => (false, set),
            };
            let mut matched = false;
            let mut idx = 0;
            while idx < spec.len() {
                if idx + 2 < spec.len() && spec[idx + 1] == '-' {
                    if ext[0] >= spec[idx] && ext[0] <= spec[idx + 2] {
                        matched = true;
                    }
                    idx += 3;
                } else {
                    if ext[0] == spec[idx] {
                        matched = true;
                    }
                    idx += 1;
                }
            }
            matched != negate && match_pattern_chars(&pat[close + 1..], &ext[1..])
        }
        c => !ext.is_empty() && ext[0] == c && match_pattern_chars(rest, &ext[1..]),
    }
}

enum ExecutionResult {
    Continue,
    Goto(GotoTarget),
    Gosub(GosubFrame),
    Return,
    Hangup,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_simple_context() {
        let input = r#"
[default]
exten => 100,1,Answer()
exten => 100,n,Playback(hello-world)
exten => 100,n,Hangup()
"#;
        let mut parser = Parser::new(input.to_string());
        let dialplan = parser.parse().unwrap();
        assert!(dialplan.contexts.contains_key("default"));
        let ctx = dialplan.get_context("default").unwrap();
        assert!(ctx.extensions.contains_key("100"));
    }

    #[test]
    fn parse_goto() {
        let input = r#"
[default]
exten => 100,1,Goto(default,200,1)
"#;
        let mut parser = Parser::new(input.to_string());
        let dialplan = parser.parse().unwrap();
        let ctx = dialplan.get_context("default").unwrap();
        let ext = ctx.extensions.get("100").unwrap();
        match ext.get_priority(1) {
            Some(Priority::Goto(target)) => {
                assert_eq!(target.exten, "200");
            }
            _ => panic!("expected Goto"),
        }
    }

    #[test]
    fn parse_set_variable() {
        let input = r#"
[default]
exten => 100,1,Set(MYVAR=hello)
"#;
        let mut parser = Parser::new(input.to_string());
        let dialplan = parser.parse().unwrap();
        let ctx = dialplan.get_context("default").unwrap();
        let ext = ctx.extensions.get("100").unwrap();
        match ext.get_priority(1) {
            Some(Priority::Set(set_var)) => {
                assert_eq!(set_var.name, "MYVAR");
            }
            _ => panic!("expected Set"),
        }
    }

    #[test]
    fn parse_dial() {
        let input = r#"
[default]
exten => 100,1,Dial(SIP/200,30)
"#;
        let mut parser = Parser::new(input.to_string());
        let dialplan = parser.parse().unwrap();
        let ctx = dialplan.get_context("default").unwrap();
        let ext = ctx.extensions.get("100").unwrap();
        match ext.get_priority(1) {
            Some(Priority::Dial(args)) => {
                assert_eq!(args.technology, "SIP");
                assert_eq!(args.destination, "200");
                assert_eq!(args.timeout, Some(30));
            }
            _ => panic!("expected Dial"),
        }
    }

    #[test]
    fn pattern_matching() {
        let input = r#"
[default]
exten => _X.,1,NoOp(pattern matched)
"#;
        let mut parser = Parser::new(input.to_string());
        let dialplan = parser.parse().unwrap();
        let ctx = dialplan.get_context("default").unwrap();
        assert!(ctx.extensions.contains_key("_X."));
    }

    fn parse(input: &str) -> Dialplan {
        Parser::new(input.to_string())
            .parse()
            .expect("dialplan parses")
    }

    #[test]
    fn n_and_same_priorities_are_sequential() {
        let dialplan = parse(
            r#"
[internal]
exten => 100,1,NoOp(first)
same => n,Set(TARGET=200)
exten => 100,n,Dial(SIP/${TARGET},30)
"#,
        );
        let ctx = dialplan.get_context("internal").unwrap();
        let ext = ctx.extensions.get("100").unwrap();
        let mut priorities: Vec<u32> = ext.priorities.keys().copied().collect();
        priorities.sort();
        assert_eq!(priorities, vec![1, 2, 3]);
        assert!(matches!(ext.get_priority(1), Some(Priority::NoOp(_))));
        assert!(matches!(ext.get_priority(2), Some(Priority::Set(_))));
        assert!(matches!(ext.get_priority(3), Some(Priority::Dial(_))));
    }

    #[test]
    fn asterisk_patterns_match_as_expected() {
        let engine = DialplanEngine::new(Dialplan::new());
        assert!(engine.match_pattern("_NXXNXXXXXX", "2125551234"));
        assert!(!engine.match_pattern("_NXXNXXXXXX", "1125551234"));
        assert!(engine.match_pattern("_+1X.", "+15551234"));
        assert!(engine.match_pattern("_8XX", "800"));
        assert!(!engine.match_pattern("_8XX", "80"));
        assert!(engine.match_pattern("_X.", "12"));
        assert!(!engine.match_pattern("_X.", "1"));
        assert!(!engine.match_pattern("_X.", ""));
        assert!(engine.match_pattern("_8[0-9]9", "819"));
        assert!(!engine.match_pattern("_8[0-9]9", "8a9"));
    }

    #[test]
    fn patterns_are_selected_most_specific_first() {
        let dialplan = parse(
            r#"
[internal]
exten => _X.,1,Dial(SIP/local/${EXTEN})
exten => _NXXNXXXXXX,1,Dial(SIP/national/${EXTEN})
exten => _+1X.,1,Dial(SIP/international/${EXTEN})
"#,
        );
        let mut engine = DialplanEngine::new(dialplan);
        let flow = engine.run("internal", "2125551234").unwrap();
        assert!(matches!(
            flow.actions.first(),
            Some(DialplanAction::Dial { destination, .. }) if destination == "national/2125551234"
        ));
        let flow = engine.run("internal", "+15551234").unwrap();
        assert!(matches!(
            flow.actions.first(),
            Some(DialplanAction::Dial { destination, .. }) if destination == "international/+15551234"
        ));
        let flow = engine.run("internal", "1234").unwrap();
        assert!(matches!(
            flow.actions.first(),
            Some(DialplanAction::Dial { destination, .. }) if destination == "local/1234"
        ));
    }

    #[test]
    fn run_substitutes_variables_and_builtins() {
        let dialplan = parse(
            r#"
[internal]
exten => 100,1,Set(TARGET=200)
same => n,Dial(SIP/${TARGET}/${EXTEN},30)
"#,
        );
        let mut engine = DialplanEngine::new(dialplan);
        engine.set_variable("CALLERID(num)", "alice");
        let flow = engine.run("internal", "100").unwrap();
        assert_eq!(
            flow.variables.get("TARGET").map(String::as_str),
            Some("200")
        );
        assert_eq!(
            flow.actions,
            vec![DialplanAction::Dial {
                technology: "SIP".to_string(),
                destination: "200/100".to_string(),
                timeout: Some(30),
                options: None,
            }]
        );
    }

    #[test]
    fn gotoif_takes_true_or_false_branch() {
        let dialplan = parse(
            r#"
[internal]
exten => 100,1,GotoIf($[${FLAG} = yes]?200,1:300,1)
exten => 200,1,Answer()
same => n,Playback(welcome)
exten => 300,1,Hangup(17)
"#,
        );
        let mut engine = DialplanEngine::new(dialplan.clone());
        engine.set_variable("FLAG", "yes");
        let flow = engine.run("internal", "100").unwrap();
        assert_eq!(
            flow.actions,
            vec![
                DialplanAction::Answer,
                DialplanAction::Playback {
                    file: "welcome".to_string(),
                    background: false
                }
            ]
        );

        let mut engine = DialplanEngine::new(dialplan);
        engine.set_variable("FLAG", "no");
        let flow = engine.run("internal", "100").unwrap();
        assert_eq!(
            flow.actions,
            vec![DialplanAction::Hangup { cause: Some(17) }]
        );
    }

    #[test]
    fn ai_application_parses_and_executes_into_action() {
        let dialplan = parse(
            r#"
[internal]
exten => 900,1,AI(say=Hello ${CALLERID(num)}, listen=on, language=id-ID, voice=alloy)
exten => 901,1,AI(Welcome)
exten => 902,1,AI(listen=off)
exten => 903,1,AI(say=Hello, transfer=100, transfer_on=Mock transcript)
"#,
        );
        let mut engine = DialplanEngine::new(dialplan.clone());
        engine.set_variable("CALLERID(num)", "alice");
        let flow = engine.run("internal", "900").unwrap();
        assert_eq!(
            flow.actions,
            vec![DialplanAction::Ai {
                greeting: Some("Hello alice".to_string()),
                listen: true,
                language: Some("id-ID".to_string()),
                voice: Some("alloy".to_string()),
                transfer: None,
                transfer_on: None,
            }]
        );

        let flow = DialplanEngine::new(dialplan.clone())
            .run("internal", "901")
            .unwrap();
        assert_eq!(
            flow.actions,
            vec![DialplanAction::Ai {
                greeting: Some("Welcome".to_string()),
                listen: true,
                language: None,
                voice: None,
                transfer: None,
                transfer_on: None,
            }]
        );

        let flow = DialplanEngine::new(dialplan.clone())
            .run("internal", "902")
            .unwrap();
        assert_eq!(
            flow.actions,
            vec![DialplanAction::Ai {
                greeting: None,
                listen: false,
                language: None,
                voice: None,
                transfer: None,
                transfer_on: None,
            }]
        );

        let flow = DialplanEngine::new(dialplan)
            .run("internal", "903")
            .unwrap();
        assert_eq!(
            flow.actions,
            vec![DialplanAction::Ai {
                greeting: Some("Hello".to_string()),
                listen: true,
                language: None,
                voice: None,
                transfer: Some("100".to_string()),
                transfer_on: Some("Mock transcript".to_string()),
            }]
        );
    }

    #[test]
    fn collects_background_and_record_actions() {
        let dialplan = parse(
            r#"
[internal]
exten => 100,1,Answer()
same => n,Background(moh)
same => n,Record(call.wav)
"#,
        );
        let mut engine = DialplanEngine::new(dialplan);
        let flow = engine.run("internal", "100").unwrap();
        assert_eq!(
            flow.actions,
            vec![
                DialplanAction::Answer,
                DialplanAction::Playback {
                    file: "moh".to_string(),
                    background: true
                },
                DialplanAction::Record {
                    file: "call.wav".to_string()
                }
            ]
        );
    }
}
