#![no_std]

use core::fmt::{self, Write};

const PAIRS: usize = 256;
const BINDINGS: usize = 32;
const SYMBOL: usize = 16;
const DEPTH: usize = 32;

#[derive(Clone, Copy, PartialEq, Eq)]
struct Name {
    bytes: [u8; SYMBOL],
    len: u8,
}

impl Name {
    const EMPTY: Self = Self {
        bytes: [0; SYMBOL],
        len: 0,
    };

    fn new(bytes: &[u8]) -> Option<Self> {
        if bytes.is_empty() || bytes.len() > SYMBOL || !bytes.is_ascii() {
            return None;
        }
        let mut name = Self::EMPTY;
        name.bytes[..bytes.len()].copy_from_slice(bytes);
        name.len = bytes.len() as u8;
        Some(name)
    }

    fn as_str(&self) -> &str {
        core::str::from_utf8(&self.bytes[..self.len as usize]).unwrap()
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Value {
    Integer(i64),
    Symbol(Name),
    Nil,
    Boolean(bool),
    Pair(u16),
}

#[derive(Clone, Copy)]
struct Pair {
    car: Value,
    cdr: Value,
}

impl Pair {
    const EMPTY: Self = Self {
        car: Value::Nil,
        cdr: Value::Nil,
    };
}

#[derive(Clone, Copy)]
struct Binding {
    name: Name,
    value: Value,
    used: bool,
}

impl Binding {
    const EMPTY: Self = Self {
        name: Name::EMPTY,
        value: Value::Nil,
        used: false,
    };
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Error {
    Syntax,
    Name,
    Arity,
    Type,
    DivisionByZero,
    Overflow,
    Capacity,
    Depth,
    TrailingInput,
    Output,
}

impl Error {
    pub const fn message(self) -> &'static str {
        match self {
            Self::Syntax => "syntax error",
            Self::Name => "unknown name",
            Self::Arity => "wrong number of arguments",
            Self::Type => "wrong argument type",
            Self::DivisionByZero => "division by zero",
            Self::Overflow => "integer overflow",
            Self::Capacity => "interpreter capacity reached",
            Self::Depth => "expression is too deeply nested",
            Self::TrailingInput => "unexpected input after expression",
            Self::Output => "result is too long to print",
        }
    }
}

pub struct Interpreter {
    pairs: [Pair; PAIRS],
    live: [bool; PAIRS],
    marked: [bool; PAIRS],
    bindings: [Binding; BINDINGS],
}

impl Interpreter {
    pub const fn new() -> Self {
        Self {
            pairs: [Pair::EMPTY; PAIRS],
            live: [false; PAIRS],
            marked: [false; PAIRS],
            bindings: [Binding::EMPTY; BINDINGS],
        }
    }

    /// Evaluate one expression and write its result as readable Lisp.
    /// Bindings survive between calls; unreferenced pairs are reclaimed.
    pub fn eval(&mut self, input: &str, output: &mut [u8]) -> Result<usize, Error> {
        let result = self.eval_inner(input, output);
        self.collect();
        result
    }

    fn eval_inner(&mut self, input: &str, output: &mut [u8]) -> Result<usize, Error> {
        let mut parser = Parser {
            input: input.as_bytes(),
            at: 0,
            depth: 0,
        };
        parser.space();
        if parser.at == parser.input.len() {
            return Err(Error::Syntax);
        }
        let form = self.parse(&mut parser)?;
        parser.space();
        if parser.at != parser.input.len() {
            return Err(Error::TrailingInput);
        }
        let value = self.evaluate(form, 0)?;
        let mut writer = Output {
            bytes: output,
            len: 0,
        };
        self.print(value, &mut writer, 0)
            .map_err(|_| Error::Output)?;
        Ok(writer.len)
    }

    fn allocate(&mut self, car: Value, cdr: Value) -> Result<Value, Error> {
        let Some(i) = self.live.iter().position(|&used| !used) else {
            return Err(Error::Capacity);
        };
        self.live[i] = true;
        self.pairs[i] = Pair { car, cdr };
        Ok(Value::Pair(i as u16))
    }

    fn parse(&mut self, p: &mut Parser<'_>) -> Result<Value, Error> {
        p.space();
        if p.depth >= DEPTH {
            return Err(Error::Depth);
        }
        let Some(&b) = p.input.get(p.at) else {
            return Err(Error::Syntax);
        };
        match b {
            b'(' => {
                p.at += 1;
                p.depth += 1;
                p.space();
                let mut head = Value::Nil;
                let mut tail: Option<usize> = None;
                while p.input.get(p.at) != Some(&b')') {
                    if p.at == p.input.len() {
                        return Err(Error::Syntax);
                    }
                    let value = self.parse(p)?;
                    let cell = self.allocate(value, Value::Nil)?;
                    let Value::Pair(index) = cell else {
                        unreachable!()
                    };
                    if let Some(last) = tail {
                        self.pairs[last].cdr = cell;
                    } else {
                        head = cell;
                    }
                    tail = Some(index as usize);
                    p.space();
                }
                p.at += 1;
                p.depth -= 1;
                Ok(head)
            }
            b')' => Err(Error::Syntax),
            b'\'' => {
                p.at += 1;
                let quoted = self.parse(p)?;
                let tail = self.allocate(quoted, Value::Nil)?;
                self.allocate(Value::Symbol(Name::new(b"quote").unwrap()), tail)
            }
            _ => self.atom(p),
        }
    }

    fn atom(&self, p: &mut Parser<'_>) -> Result<Value, Error> {
        let start = p.at;
        while let Some(&b) = p.input.get(p.at) {
            if b.is_ascii_whitespace() || matches!(b, b'(' | b')' | b'\'') {
                break;
            }
            p.at += 1;
        }
        if p.at == start {
            return Err(Error::Syntax);
        }
        let token = &p.input[start..p.at];
        if token == b"nil" {
            return Ok(Value::Nil);
        }
        if token == b"t" {
            return Ok(Value::Boolean(true));
        }
        if let Ok(number) = core::str::from_utf8(token).unwrap_or("").parse::<i64>() {
            return Ok(Value::Integer(number));
        }
        Name::new(token).map(Value::Symbol).ok_or(Error::Syntax)
    }

    fn evaluate(&mut self, value: Value, depth: usize) -> Result<Value, Error> {
        if depth >= DEPTH {
            return Err(Error::Depth);
        }
        match value {
            Value::Symbol(name) => {
                if name == Name::new(b"t").unwrap() {
                    return Ok(Value::Boolean(true));
                }
                if name == Name::new(b"nil").unwrap() {
                    return Ok(Value::Nil);
                }
                self.bindings
                    .iter()
                    .find(|b| b.used && b.name == name)
                    .map(|b| b.value)
                    .ok_or(Error::Name)
            }
            Value::Pair(i) => {
                let Pair {
                    car: Value::Symbol(op),
                    cdr: args,
                } = self.pairs[i as usize]
                else {
                    return Err(Error::Type);
                };
                match op.as_str() {
                    "quote" => self.one(args),
                    "if" => {
                        let (test, rest) = self.pop(args)?;
                        let (yes, rest) = self.pop(rest)?;
                        let (no, rest) = self.pop(rest)?;
                        self.no_more(rest)?;
                        if Self::truthy(self.evaluate(test, depth + 1)?) {
                            self.evaluate(yes, depth + 1)
                        } else {
                            self.evaluate(no, depth + 1)
                        }
                    }
                    "define" => {
                        let (Value::Symbol(name), rest) = self.pop(args)? else {
                            return Err(Error::Type);
                        };
                        let (form, rest) = self.pop(rest)?;
                        self.no_more(rest)?;
                        let value = self.evaluate(form, depth + 1)?;
                        self.define(name, value)?;
                        Ok(value)
                    }
                    "list" => {
                        let mut values = Value::Nil;
                        let mut tail: Option<usize> = None;
                        let mut args = args;
                        while let Value::Pair(i) = args {
                            let form = self.pairs[i as usize].car;
                            let value = self.evaluate(form, depth + 1)?;
                            let Value::Pair(cell) = self.allocate(value, Value::Nil)? else {
                                unreachable!()
                            };
                            let cell = cell as usize;
                            if let Some(last) = tail {
                                self.pairs[last].cdr = Value::Pair(cell as u16);
                            } else {
                                values = Value::Pair(cell as u16);
                            }
                            tail = Some(cell);
                            args = self.pairs[i as usize].cdr;
                        }
                        if args != Value::Nil {
                            return Err(Error::Type);
                        }
                        Ok(values)
                    }
                    "cons" => {
                        let (a, rest) = self.pop(args)?;
                        let (d, rest) = self.pop(rest)?;
                        self.no_more(rest)?;
                        let (a, d) = (self.evaluate(a, depth + 1)?, self.evaluate(d, depth + 1)?);
                        self.allocate(a, d)
                    }
                    "car" | "cdr" => {
                        let (form, rest) = self.pop(args)?;
                        self.no_more(rest)?;
                        match self.evaluate(form, depth + 1)? {
                            Value::Pair(i) => Ok(if op.as_str() == "car" {
                                self.pairs[i as usize].car
                            } else {
                                self.pairs[i as usize].cdr
                            }),
                            Value::Nil => Ok(Value::Nil),
                            _ => Err(Error::Type),
                        }
                    }
                    "null?" => {
                        let (form, rest) = self.pop(args)?;
                        self.no_more(rest)?;
                        Ok(Value::Boolean(
                            self.evaluate(form, depth + 1)? == Value::Nil,
                        ))
                    }
                    "not" => {
                        let (form, rest) = self.pop(args)?;
                        self.no_more(rest)?;
                        Ok(Value::Boolean(!Self::truthy(
                            self.evaluate(form, depth + 1)?,
                        )))
                    }
                    "=" | "<" | ">" | "<=" | ">=" => self.compare(op.as_str(), args, depth + 1),
                    "+" | "-" | "*" | "/" => self.arithmetic(op.as_str(), args, depth + 1),
                    _ => Err(Error::Name),
                }
            }
            other => Ok(other),
        }
    }

    fn pop(&self, list: Value) -> Result<(Value, Value), Error> {
        match list {
            Value::Pair(i) => {
                let pair = self.pairs[i as usize];
                Ok((pair.car, pair.cdr))
            }
            _ => Err(Error::Arity),
        }
    }

    fn one(&self, args: Value) -> Result<Value, Error> {
        let (value, rest) = self.pop(args)?;
        self.no_more(rest)?;
        Ok(value)
    }

    fn no_more(&self, args: Value) -> Result<(), Error> {
        if args == Value::Nil {
            Ok(())
        } else {
            Err(Error::Arity)
        }
    }

    fn define(&mut self, name: Name, value: Value) -> Result<(), Error> {
        if let Some(slot) = self.bindings.iter_mut().find(|b| b.used && b.name == name) {
            slot.value = value;
            return Ok(());
        }
        let Some(slot) = self.bindings.iter_mut().find(|b| !b.used) else {
            return Err(Error::Capacity);
        };
        *slot = Binding {
            name,
            value,
            used: true,
        };
        Ok(())
    }

    fn truthy(value: Value) -> bool {
        !matches!(value, Value::Nil | Value::Boolean(false))
    }

    fn arithmetic(&mut self, op: &str, mut args: Value, depth: usize) -> Result<Value, Error> {
        let mut total: Option<i64> = None;
        let mut count = 0;
        while let Value::Pair(i) = args {
            let pair = self.pairs[i as usize];
            let Value::Integer(n) = self.evaluate(pair.car, depth + 1)? else {
                return Err(Error::Type);
            };
            total = Some(match (op, total) {
                ("+", None) => n,
                ("+", Some(a)) => a.checked_add(n).ok_or(Error::Overflow)?,
                ("*", None) => n,
                ("*", Some(a)) => a.checked_mul(n).ok_or(Error::Overflow)?,
                ("-", None) => n,
                ("-", Some(a)) => a.checked_sub(n).ok_or(Error::Overflow)?,
                ("/", None) => n,
                ("/", Some(_)) if n == 0 => return Err(Error::DivisionByZero),
                ("/", Some(a)) => a.checked_div(n).ok_or(Error::Overflow)?,
                _ => unreachable!(),
            });
            count += 1;
            args = pair.cdr;
        }
        if args != Value::Nil {
            return Err(Error::Type);
        }
        match op {
            "+" => Ok(Value::Integer(total.unwrap_or(0))),
            "*" => Ok(Value::Integer(total.unwrap_or(1))),
            "-" if count == 0 => Err(Error::Arity),
            "-" if count == 1 => total
                .unwrap()
                .checked_neg()
                .map(Value::Integer)
                .ok_or(Error::Overflow),
            "-" => Ok(Value::Integer(total.unwrap())),
            "/" if count < 2 => Err(Error::Arity),
            "/" => Ok(Value::Integer(total.unwrap())),
            _ => unreachable!(),
        }
    }

    fn compare(&mut self, op: &str, args: Value, depth: usize) -> Result<Value, Error> {
        let (first, rest) = self.pop(args)?;
        let (second, rest) = self.pop(rest)?;
        self.no_more(rest)?;
        let (Value::Integer(a), Value::Integer(b)) = (
            self.evaluate(first, depth + 1)?,
            self.evaluate(second, depth + 1)?,
        ) else {
            return Err(Error::Type);
        };
        Ok(Value::Boolean(match op {
            "=" => a == b,
            "<" => a < b,
            ">" => a > b,
            "<=" => a <= b,
            ">=" => a >= b,
            _ => unreachable!(),
        }))
    }

    fn print(&self, value: Value, out: &mut Output<'_>, depth: usize) -> fmt::Result {
        if depth >= DEPTH {
            return out.write_str("#<deep>");
        }
        match value {
            Value::Integer(n) => write!(out, "{n}"),
            Value::Symbol(name) => out.write_str(name.as_str()),
            Value::Nil => out.write_str("nil"),
            Value::Boolean(true) => out.write_str("t"),
            Value::Boolean(false) => out.write_str("nil"),
            Value::Pair(i) => {
                out.write_char('(')?;
                let mut value = Value::Pair(i);
                let mut first = true;
                while let Value::Pair(i) = value {
                    if !first {
                        out.write_char(' ')?;
                    }
                    let pair = self.pairs[i as usize];
                    self.print(pair.car, out, depth + 1)?;
                    value = pair.cdr;
                    first = false;
                }
                if value != Value::Nil {
                    out.write_str(" . ")?;
                    self.print(value, out, depth + 1)?;
                }
                out.write_char(')')
            }
        }
    }

    fn collect(&mut self) {
        self.marked.fill(false);
        let mut pending = [Value::Nil; PAIRS];
        let mut len = 0;
        for binding in self.bindings.iter().filter(|b| b.used) {
            if let Value::Pair(i) = binding.value {
                if self.marked[i as usize] {
                    continue;
                }
                self.marked[i as usize] = true;
                pending[len] = binding.value;
                len += 1;
            }
        }
        while len > 0 {
            len -= 1;
            let Value::Pair(i) = pending[len] else {
                continue;
            };
            let i = i as usize;
            for value in [self.pairs[i].car, self.pairs[i].cdr] {
                if let Value::Pair(i) = value {
                    if !self.marked[i as usize] {
                        self.marked[i as usize] = true;
                        pending[len] = value;
                        len += 1;
                    }
                }
            }
        }
        for i in 0..PAIRS {
            self.live[i] = self.marked[i];
            if !self.live[i] {
                self.pairs[i] = Pair::EMPTY;
            }
        }
    }
}

struct Parser<'a> {
    input: &'a [u8],
    at: usize,
    depth: usize,
}

impl Parser<'_> {
    fn space(&mut self) {
        while self.input.get(self.at).is_some_and(u8::is_ascii_whitespace) {
            self.at += 1;
        }
    }
}

struct Output<'a> {
    bytes: &'a mut [u8],
    len: usize,
}

impl Write for Output<'_> {
    fn write_str(&mut self, s: &str) -> fmt::Result {
        let end = self.len + s.len();
        if end > self.bytes.len() {
            return Err(fmt::Error);
        }
        self.bytes[self.len..end].copy_from_slice(s.as_bytes());
        self.len = end;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    extern crate std;

    use super::*;
    use std::string::String;

    fn eval(i: &mut Interpreter, s: &str) -> Result<String, Error> {
        let mut output = [0; 128];
        let n = i.eval(s, &mut output)?;
        Ok(core::str::from_utf8(&output[..n]).unwrap().into())
    }

    #[test]
    fn arithmetic_and_conditionals() {
        let mut i = Interpreter::new();
        assert_eq!(eval(&mut i, "(+ 1 (* 2 3))"), Ok("7".into()));
        assert_eq!(eval(&mut i, "(/ 20 3)"), Ok("6".into()));
        assert_eq!(eval(&mut i, "(if (> 4 2) 'yes 'no)"), Ok("yes".into()));
        assert_eq!(eval(&mut i, "(+ 1) trailing"), Err(Error::TrailingInput));
        assert_eq!(eval(&mut i, "(/ 1 0)"), Err(Error::DivisionByZero));
    }

    #[test]
    fn definitions_and_lists_survive_across_inputs() {
        let mut i = Interpreter::new();
        assert_eq!(eval(&mut i, "(define answer 42)"), Ok("42".into()));
        assert_eq!(eval(&mut i, "(+ answer 8)"), Ok("50".into()));
        assert_eq!(
            eval(&mut i, "(define xs '(1 two 3))"),
            Ok("(1 two 3)".into())
        );
        assert_eq!(eval(&mut i, "(car xs)"), Ok("1".into()));
        assert_eq!(eval(&mut i, "(cdr xs)"), Ok("(two 3)".into()));
        for _ in 0..500 {
            assert_eq!(eval(&mut i, "(+ answer 1)"), Ok("43".into()));
        }
    }

    #[test]
    fn errors_are_reported_and_do_not_poison_next_input() {
        let mut i = Interpreter::new();
        assert_eq!(eval(&mut i, "(unknown 1)"), Err(Error::Name));
        assert_eq!(eval(&mut i, "(+ 1 t)"), Err(Error::Type));
        assert_eq!(eval(&mut i, "'(unfinished"), Err(Error::Syntax));
        assert_eq!(eval(&mut i, "(+ 1 2)"), Ok("3".into()));
    }

    #[test]
    fn oversized_expression_is_reclaimed_after_error() {
        let mut i = Interpreter::new();
        let mut expression = String::from("(");
        for _ in 0..PAIRS + 1 {
            expression.push_str("1 ");
        }
        expression.push(')');
        assert_eq!(eval(&mut i, &expression), Err(Error::Capacity));
        assert_eq!(eval(&mut i, "(+ 2 3)"), Ok("5".into()));
    }
}
