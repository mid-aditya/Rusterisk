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

        while !self.is_eof() {
            self.skip_whitespace_and_comments();

            if self.is_eof() || self.peek() == Some('[') {
                break;
            }

            // Parse extension line: exten => pattern,priority,application(args)
            if self.starts_with("exten")
                || self.starts_with("exten=>")
                || self.starts_with("exten =")
            {
                let (exten_pattern, priority, action) = self.parse_extension_line()?;
                context
                    .extensions
                    .entry(exten_pattern.clone())
                    .or_insert_with(|| Extension::new(exten_pattern))
                    .add_priority(priority, action);
            } else if self.starts_with("include") || self.starts_with("include=>") {
                // Parse include => context
                self.parse_include(&mut context)?;
            } else {
                // Skip unrecognized lines
                self.skip_line();
            }
        }

        Ok(context)
    }

    fn parse_extension_line(&mut self) -> Result<(String, u32, Priority), DialplanError> {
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

    fn parse_priority(&mut self) -> Result<u32, DialplanError> {
        if self.peek() == Some('n') || self.peek() == Some('N') {
            // "n" means next priority - we'll resolve later
            self.advance(1);
            return Ok(u32::MAX); // Special marker for "next"
        }

        // Parse number
        let start = self.position;
        while !self.is_eof() && self.peek().unwrap().is_ascii_digit() {
            self.advance(1);
        }
        let num_str = &self.input[start..self.position];
        num_str
            .parse()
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
            let args = self.parse_args()?;
            self.expect(')')?;

            // Handle special applications
            return Ok(self.make_priority_app(name, args));
        }

        // No arguments
        Ok(self.make_priority_app(name, vec![]))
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
            _ => Priority::App(AppCall { name, args }),
        }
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

    pub fn execute(
        &mut self,
        context: &str,
        exten: &str,
        priority: u32,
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
            let result =
                self.execute_action(&action, &current_context, &current_exten, current_priority)?;

            match result {
                ExecutionResult::Continue => {
                    // Move to next priority
                    if let Some(next) = next_priority {
                        current_priority = next;
                    } else {
                        break; // No more priorities
                    }
                }
                ExecutionResult::Goto(target) => {
                    current_context = target.context.unwrap_or(current_context);
                    current_exten = target.exten;
                    // Need to re-get extension for resolve_priority
                    let ctx = self.dialplan.get_context(&current_context).ok_or_else(|| {
                        DialplanError::ExtensionNotFound {
                            context: current_context.clone(),
                            exten: current_exten.clone(),
                            priority: current_priority,
                        }
                    })?;
                    let ext = ctx.extensions.get(&current_exten).ok_or_else(|| {
                        DialplanError::ExtensionNotFound {
                            context: current_context.clone(),
                            exten: current_exten.clone(),
                            priority: current_priority,
                        }
                    })?;
                    current_priority =
                        self.resolve_priority(target.priority, current_priority, ext)?;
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
        // First try exact match
        if ctx.extensions.contains_key(exten) {
            return Ok(exten.to_string());
        }

        // Try pattern matching (simplified)
        for pattern in ctx.extensions.keys() {
            if self.match_pattern(pattern, exten) {
                return Ok(pattern.clone());
            }
        }

        Err(DialplanError::ExtensionNotFound {
            context: ctx.name.clone(),
            exten: exten.to_string(),
            priority: 1,
        })
    }

    fn match_pattern(&self, pattern: &str, exten: &str) -> bool {
        // Simplified pattern matching
        // Full implementation would handle _X., _NXXNXXXXXX, etc.
        if pattern.starts_with('_') {
            let regex_pattern = pattern
                .replace('X', "[0-9]")
                .replace('Z', "[1-9]")
                .replace('N', "[2-9]")
                .replace('.', ".*");
            regex::Regex::new(&format!("^{}$", regex_pattern))
                .map(|re| re.is_match(exten))
                .unwrap_or(false)
        } else {
            pattern == exten
        }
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
            PrioritySpec::Label(_) => {
                // Labels not fully implemented yet
                Ok(current)
            }
        }
    }

    fn execute_action(
        &mut self,
        action: &Priority,
        context: &str,
        exten: &str,
        priority: u32,
    ) -> Result<ExecutionResult, DialplanError> {
        match action {
            Priority::App(app) => {
                // Execute application (hook for external apps)
                tracing::debug!(app = %app.name, args = ?app.args, "Executing app");
                Ok(ExecutionResult::Continue)
            }
            Priority::Goto(target) => Ok(ExecutionResult::Goto(target.clone())),
            Priority::GotoIf(goto_if) => {
                let cond = self.eval_condition(&goto_if.condition)?;
                Ok(ExecutionResult::Goto(if cond {
                    goto_if.true_target.clone()
                } else {
                    goto_if.false_target.clone()
                }))
            }
            Priority::ExecIf(exec_if) => {
                let cond = self.eval_condition(&exec_if.condition)?;
                if cond {
                    // Execute the app
                    tracing::debug!(app = %exec_if.app.name, args = ?exec_if.app.args, "ExecIf true, executing app");
                }
                Ok(ExecutionResult::Continue)
            }
            Priority::Gosub(target) => {
                let frame = GosubFrame {
                    context: target.context.clone().unwrap_or(context.to_string()),
                    exten: target.exten.clone(),
                    priority: self.resolve_priority(
                        target.priority.clone(),
                        priority,
                        &Extension::new("".to_string()),
                    )?,
                    return_context: context.to_string(),
                    return_exten: exten.to_string(),
                    return_priority: priority + 1,
                };
                Ok(ExecutionResult::Gosub(frame))
            }
            Priority::Return => Ok(ExecutionResult::Return),
            Priority::Set(set_var) => {
                let value = self.eval_expr(&set_var.value)?;
                self.variables.insert(set_var.name.clone(), value);
                Ok(ExecutionResult::Continue)
            }
            Priority::NoOp(msg) => {
                tracing::debug!(message = %msg, "NoOp");
                Ok(ExecutionResult::Continue)
            }
            Priority::Hangup(_) => Ok(ExecutionResult::Hangup),
            Priority::Answer => {
                tracing::debug!("Answer");
                Ok(ExecutionResult::Continue)
            }
            Priority::Dial(args) => {
                tracing::debug!(tech = %args.technology, dest = %args.destination, "Dial");
                Ok(ExecutionResult::Continue)
            }
            Priority::Wait(secs) => {
                tracing::debug!(seconds = %secs, "Wait");
                Ok(ExecutionResult::Continue)
            }
            Priority::Playback(file) => {
                tracing::debug!(file = %file, "Playback");
                Ok(ExecutionResult::Continue)
            }
            Priority::Background(file) => {
                tracing::debug!(file = %file, "Background");
                Ok(ExecutionResult::Continue)
            }
            Priority::Voicemail(mailbox) => {
                tracing::debug!(mailbox = %mailbox, "Voicemail");
                Ok(ExecutionResult::Continue)
            }
            Priority::Queue(queue) => {
                tracing::debug!(queue = %queue, "Queue");
                Ok(ExecutionResult::Continue)
            }
            Priority::Other(s) => {
                tracing::debug!(action = %s, "Other action");
                Ok(ExecutionResult::Continue)
            }
        }
    }

    fn eval_condition(&self, expr: &Expr) -> Result<bool, DialplanError> {
        // Simplified condition evaluation
        match expr {
            Expr::Literal(s) => Ok(!s.is_empty() && s != "0" && s.to_lowercase() != "false"),
            Expr::Variable(name) => Ok(self
                .variables
                .get(name)
                .map(|v| !v.is_empty() && v != "0")
                .unwrap_or(false)),
            _ => Ok(false),
        }
    }

    fn eval_expr(&self, expr: &Expr) -> Result<String, DialplanError> {
        match expr {
            Expr::Literal(s) => Ok(s.clone()),
            Expr::Variable(name) => Ok(self.variables.get(name).cloned().unwrap_or_default()),
            Expr::FunctionCall { name, args: _ } => {
                // Built-in functions
                match name.to_uppercase().as_str() {
                    "CALLERID" => Ok("Unknown".to_string()),
                    "CHANNEL" => Ok("SIP/unknown".to_string()),
                    "STRFTIME" => Ok(chrono::Utc::now().format("%Y-%m-%d %H:%M:%S").to_string()),
                    _ => Ok("".to_string()),
                }
            }
            _ => Ok("".to_string()),
        }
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
}
