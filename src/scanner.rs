use std::str::Chars;

use Token::*;

use crate::ast::Span;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(u8)]
pub enum Token {
    Eof,
    Error,

    Comment,

    Plus,
    PlusEqual,
    Minus,
    MinusEqual,
    Star,
    StarEqual,
    Slash,
    SlashEqual,
    Colon,
    ColonColon,
    Semicolon,
    Comma,
    Dot,
    Greater,
    GreaterEqual,
    Less,
    LessEqual,
    Bang,
    BangEqual,
    Equal,
    EqualEqual,
    RightArrow,
    Bar,
    BarEqual,
    Ampersand,
    AmpersandEqual,
    BarBar,
    AmpersandAmpersand,
    OpenParen,
    CloseParen,
    OpenBrace,
    CloseBrace,
    OpenBracket,
    CloseBracket,
    Identifier,

    IntegerLiteral,
    NumberLiteral,
    StringLiteral,

    // Keywords
    FnKw,
    LetKw,
    ReturnKw,
    BreakKw,
    ContinueKw,
    IfKw,
    ElseKw,
    WhileKw,
    ForKw,
    LoopKw,
    TrueKw,
    FalseKw,
    StructKw,
    BoxKw,
    DropKw,
}

#[derive(Clone)]
pub struct Scanner<'a> {
    source: &'a str,
    current: Chars<'a>,
    start: usize,
    error_message: &'a str,
}

impl<'a> Scanner<'a> {
    pub fn new(source: &'a str) -> Self {
        Self {
            source,
            current: source.chars(),
            start: 0,
            error_message: "",
        }
    }

    pub fn scan_token(&mut self) -> Token {
        self.skip_whitespace();
        self.start = self.pos();
        let Some(c) = self.current.next() else {
            return Eof;
        };
        match c {
            '+' => self.eat('=', PlusEqual).unwrap_or(Plus),
            '-' => self
                .eat('=', MinusEqual)
                .or_else(|| self.eat('>', RightArrow))
                .unwrap_or(Minus),
            '*' => self.eat('=', StarEqual).unwrap_or(Star),
            '/' => {
                if let Some('/') = self.peek_char() {
                    for c in self.current.by_ref() {
                        if c == '\n' {
                            break;
                        }
                    }
                    Comment
                } else {
                    self.eat('=', SlashEqual).unwrap_or(Slash)
                }
            }
            ':' => self.eat(':', ColonColon).unwrap_or(Colon),
            ';' => Semicolon,
            ',' => Comma,
            '.' => Dot,
            '>' => self.eat('=', GreaterEqual).unwrap_or(Greater),
            '<' => self.eat('=', LessEqual).unwrap_or(Less),
            '!' => self.eat('=', BangEqual).unwrap_or(Bang),
            '=' => self.eat('=', EqualEqual).unwrap_or(Equal),
            '|' => self
                .eat('=', BarEqual)
                .or_else(|| self.eat('|', BarBar))
                .unwrap_or(Bar),
            '&' => self
                .eat('=', AmpersandEqual)
                .or_else(|| self.eat('&', AmpersandAmpersand))
                .unwrap_or(Ampersand),
            '(' => OpenParen,
            ')' => CloseParen,
            '{' => OpenBrace,
            '}' => CloseBrace,
            '[' => OpenBracket,
            ']' => CloseBracket,
            '"' => self.scan_string(),
            _ => {
                if c.is_ascii_digit() {
                    return self.scan_number();
                }
                if c.is_ascii_alphabetic() || c == '_' {
                    return self.scan_identifier();
                }
                self.error_message = "Unexpected character";
                Error
            }
        }
    }

    pub fn token_text(&self) -> &'a str {
        &self.source[self.start..self.pos()]
    }

    pub fn span(&self) -> Span {
        Span::new(self.start, self.pos())
    }

    pub fn error_message(&self) -> &'a str {
        self.error_message
    }

    fn pos(&self) -> usize {
        self.source.len() - self.current.as_str().len()
    }

    fn scan_string(&mut self) -> Token {
        for c in self.current.by_ref() {
            if c == '"' {
                return StringLiteral;
            }
        }
        self.error_message = "Unterminated string literal.";
        Error
    }

    fn scan_number(&mut self) -> Token {
        while let Some(c) = self.peek_char()
            && c.is_ascii_digit()
        {
            self.current.next();
        }

        if self.peek_char() == Some('.') && self.peek_nth(1).is_some_and(|d| d.is_ascii_digit()) {
            self.current.next();
            self.current.next();
            while let Some(c) = self.peek_char()
                && c.is_ascii_digit()
            {
                self.current.next();
            }
            NumberLiteral
        } else {
            IntegerLiteral
        }
    }

    fn scan_identifier(&mut self) -> Token {
        while let Some(c) = self.peek_char()
            && (c.is_ascii_alphanumeric() || c == '_')
        {
            self.current.next();
        }

        let text = self.token_text();
        match text {
            "fn" => FnKw,
            "let" => LetKw,
            "return" => ReturnKw,
            "break" => BreakKw,
            "continue" => ContinueKw,
            "if" => IfKw,
            "else" => ElseKw,
            "while" => WhileKw,
            "for" => ForKw,
            "loop" => LoopKw,
            "true" => TrueKw,
            "false" => FalseKw,
            "struct" => StructKw,
            "box" => BoxKw,
            "drop" => DropKw,
            _ => Identifier,
        }
    }

    fn eat(&mut self, char: char, token: Token) -> Option<Token> {
        if self.peek_char() == Some(char) {
            self.current.next();
            Some(token)
        } else {
            None
        }
    }

    fn skip_whitespace(&mut self) {
        while let Some(' ' | '\r' | '\t' | '\n') = self.peek_char() {
            self.current.next();
        }
    }

    fn peek_char(&self) -> Option<char> {
        self.current.clone().next()
    }

    fn peek_nth(&self, n: usize) -> Option<char> {
        self.current.clone().nth(n)
    }
}
