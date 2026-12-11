use crate::{Result, ScriptError};
use std::cell::RefCell;
use std::collections::{BTreeMap, HashMap, VecDeque};
use std::sync::Arc;

const MAX_EXPRESSION_BYTES: usize = 64 * 1024;
const MAX_EXPRESSION_NODES: usize = 512;
const MAX_EXPRESSION_DEPTH: usize = 128;
const UNMATCHED_BRACKET: &str = "unmatched expression bracket";
const EXPRESSION_CACHE_ENTRIES: usize = 256;
const EXPRESSION_CACHE_BYTES: usize = 512 * 1024;

/// Cache syntax only. Variable reads, assignments and named values still run
/// against the current state on every evaluation. Parser modes have separate
/// keys because their compatibility/error rules deliberately differ.
#[derive(Default)]
struct ExpressionCache {
    modes: [HashMap<Vec<u8>, Arc<Node>>; 4],
    insertion_order: VecDeque<(usize, Vec<u8>, usize)>,
    bytes: usize,
}

impl ExpressionCache {
    fn insert(&mut self, mode: usize, source: &[u8], node: Arc<Node>) {
        let bytes = node.storage_bytes() + 2 * size_of::<usize>() + source.len() * 2
            + size_of::<(Vec<u8>, Arc<Node>)>() + size_of::<(usize, Vec<u8>, usize)>();
        if bytes > EXPRESSION_CACHE_BYTES { return; }
        while self.insertion_order.len() >= EXPRESSION_CACHE_ENTRIES
            || self.bytes + bytes > EXPRESSION_CACHE_BYTES
        {
            let Some((old_mode, old_source, old_bytes)) = self.insertion_order.pop_front() else { break; };
            self.modes[old_mode].remove(old_source.as_slice());
            self.bytes -= old_bytes;
        }
        self.modes[mode].insert(source.to_vec(), node);
        self.insertion_order.push_back((mode, source.to_vec(), bytes));
        self.bytes += bytes;
    }
}

thread_local! {
    static EXPRESSION_CACHE: RefCell<ExpressionCache> = RefCell::default();
}

fn cached_expression(source: &[u8], mode: usize, parse: impl FnOnce() -> Result<Node>) -> Result<Arc<Node>> {
    if let Some(node) = EXPRESSION_CACHE.with(|cache| cache.borrow().modes[mode].get(source).cloned()) {
        return Ok(node);
    }
    // Parse errors are not retained, preserving precise caller error context.
    let node = Arc::new(parse()?);
    EXPRESSION_CACHE.with(|cache| cache.borrow_mut().insert(mode, source, Arc::clone(&node)));
    Ok(node)
}

#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(crate = "serde")]
pub struct ExpressionState {
    pub shared: Vec<i32>,
    pub local: Vec<i32>,
    pub strings: BTreeMap<u32, Vec<u8>>,
    pub named: BTreeMap<String, BTreeMap<i32, i32>>,
    pub current: i32,
}

impl ExpressionState {
    pub fn new(shared_slots: usize) -> Self {
        Self {
            shared: vec![0; shared_slots],
            local: vec![0; 512],
            strings: BTreeMap::new(),
            named: BTreeMap::new(),
            current: 0,
        }
    }

    pub fn view(&mut self) -> ExpressionView<'_> {
        ExpressionView::new(&mut self.shared, &mut self.local, &self.named, self.current)
    }
}

impl Default for ExpressionState {
    fn default() -> Self {
        Self::new(2048)
    }
}

pub struct ExpressionView<'a> {
    shared: &'a mut [i32],
    local: &'a mut [i32],
    named: &'a BTreeMap<String, BTreeMap<i32, i32>>,
    current: i32,
}

impl<'a> ExpressionView<'a> {
    pub fn new(shared: &'a mut [i32], local: &'a mut [i32],
        named: &'a BTreeMap<String, BTreeMap<i32, i32>>, current: i32,
    ) -> Self {
        Self { shared, local, named, current }
    }

    pub fn from_shared_words(shared: &'a mut [u32], local: &'a mut [i32],
        named: &'a BTreeMap<String, BTreeMap<i32, i32>>, current: i32,
    ) -> Self {
        // i32 and u32 have identical alignment, width and valid bit patterns.
        // The returned slice exclusively borrows these same VM words.
        let shared = unsafe { std::slice::from_raw_parts_mut(shared.as_mut_ptr().cast(), shared.len()) };
        Self::new(shared, local, named, current)
    }

    pub(crate) fn evaluate(&mut self, source: &[u8]) -> Result<i32> {
        evaluate_root(cached_expression(source, 0, || Expression::parse(source).map(|expression| expression.0))?.as_ref(), self)
    }

    pub(crate) fn evaluate_fallback_with_text(&mut self, source: &[u8]) -> Result<i32> {
        evaluate_root(cached_expression(source, 1, || parse_fallback_with_text(source, false))?.as_ref(), self)
    }

    pub fn evaluate_kcs_parameter(&mut self, source: &[u8]) -> Result<i32> {
        eval_kcs_parameter(source, self)
    }

    pub fn evaluate_fallback(&mut self, source: &[u8]) -> Result<i32> {
        if source.len() > MAX_EXPRESSION_BYTES {
            return Err(expression_error(0, "expression is too long"));
        }
        let node = cached_expression(source, 3, || FallbackParser::parse(source, false))?;
        evaluate_root(&node, self)
    }
}

#[derive(Clone, Copy, Debug)]
enum Place {
    Shared(usize),
    Local(usize),
}

impl Place {
    fn get(self, state: &ExpressionView<'_>) -> i32 {
        match self {
            Self::Shared(index) => state.shared[index],
            Self::Local(index) => state.local[index],
        }
    }

    fn put(self, state: &mut ExpressionView<'_>, value: i32) {
        match self {
            Self::Shared(index) => state.shared[index] = value,
            Self::Local(index) => state.local[index] = value,
        }
    }
}

#[derive(Clone, Copy, Debug)]
enum Value {
    Number(i32),
    Reference(Place),
}

impl Value {
    fn load(self, state: &ExpressionView<'_>) -> i32 {
        match self {
            Self::Number(value) => value,
            Self::Reference(place) => place.get(state),
        }
    }
}

#[derive(Clone, Debug)]
enum Node {
    Number(i32),
    Current,
    Variable(bool, Box<Node>, usize),
    Named(String, Option<Box<Node>>),
    Unary(&'static str, Box<Node>, usize),
    Binary(&'static str, Box<Node>, Box<Node>, usize),
    Postfix(bool, Box<Node>, usize),
    NoWrite(Box<Node>, Option<Box<Node>>),
}

impl Node {
    fn storage_bytes(&self) -> usize {
        let children = match self {
            Self::Variable(_, node, _) | Self::Unary(_, node, _) | Self::Postfix(_, node, _) => node.storage_bytes(),
            Self::Named(name, node) => name.capacity() + node.as_ref().map_or(0, |node| node.storage_bytes()),
            Self::Binary(_, left, right, _) => left.storage_bytes() + right.storage_bytes(),
            Self::NoWrite(left, right) => left.storage_bytes() + right.as_ref().map_or(0, |node| node.storage_bytes()),
            Self::Number(_) | Self::Current => 0,
        };
        size_of::<Self>() + children
    }
}

#[derive(Clone, Debug)]
pub struct Expression(Node);

impl Expression {
    pub fn parse(source: &[u8]) -> Result<Self> {
        if source.len() > MAX_EXPRESSION_BYTES {
            return Err(expression_error(0, "expression is too long"));
        }
        let mut parser = Parser {
            source,
            position: 0,
            depth: 0,
            nodes: 0,
        };
        let node = parser.expression(1)?;
        parser.skip_space();
        if parser.position != source.len() {
            return Err(expression_error(
                parser.position,
                "expression has an unconsumed suffix",
            ));
        }
        Ok(Self(node))
    }

    pub fn evaluate(&self, state: &mut ExpressionState) -> Result<i32> {
        evaluate_root(&self.0, &mut state.view())
    }
}

pub fn eval_expression(source: &[u8], state: &mut ExpressionState) -> Result<i32> {
    state.view().evaluate(source)
}

pub fn eval_expression_parameter(source: &[u8], state: &mut ExpressionState) -> Result<i32> {
    eval_parameter(source, &mut state.view(), false)
}

fn eval_parameter(
    source: &[u8],
    state: &mut ExpressionView<'_>,
    allow_incomplete_comma: bool,
) -> Result<i32> {
    if source.len() > MAX_EXPRESSION_BYTES {
        return Err(expression_error(0, "expression is too long"));
    }
    if let Some(name) = source.trim_ascii().strip_prefix(b"%")
        && name.first().is_some_and(|byte| byte.is_ascii_alphabetic() || *byte == b'_')
        && name.iter().all(|byte| byte.is_ascii_alphanumeric() || *byte == b'_')
    {
        return Ok(0);
    }
    let scalar = source.strip_suffix(b"%").unwrap_or(source);
    let mode = if allow_incomplete_comma { 2 } else { 1 };
    evaluate_root(cached_expression(scalar, mode, || parse_fallback_with_text(scalar, allow_incomplete_comma))?.as_ref(), state)
}

pub fn eval_kcs_expression_parameter(source: &[u8], state: &mut ExpressionState) -> Result<i32> {
    state.view().evaluate_kcs_parameter(source)
}

fn eval_kcs_parameter(source: &[u8], state: &mut ExpressionView<'_>) -> Result<i32> {
    // Native 213 treats a standalone list of channel numbers, such as
    // `[0,1]` in a CST sound command, as zero in a scalar expression.
    let scalar = source.strip_suffix(b"%").unwrap_or(source);
    let parameter = scalar.trim_ascii();
    if source.len() <= MAX_EXPRESSION_BYTES
        && let Some(items) = parameter.strip_prefix(b"[").and_then(|tail| tail.strip_suffix(b"]"))
        && items.contains(&b',')
        && items.split(|&byte| byte == b',').all(|item| {
            let item = item.trim_ascii();
            let digits = item.strip_prefix(b"-").or_else(|| item.strip_prefix(b"+")).unwrap_or(item);
            !digits.is_empty() && digits.iter().all(u8::is_ascii_digit)
        })
    {
        return Ok(0);
    }
    match eval_parameter(source, state, true) {
        // Native 213 returns zero on a bracket mismatch, including fragments
        // such as `[2` and `3]` from an earlier comma-delimited split.
        Err(ScriptError::InvalidExpression { message, .. }) if message == UNMATCHED_BRACKET => Ok(0),
        // Native 213 returns zero for incomplete equality conditions in CST.
        Err(ScriptError::InvalidExpression { offset, message })
            if message == "expression operand is missing" && scalar[offset..].starts_with(b"==") =>
        {
            Ok(0)
        }
        // A leading slash or comma can be a standalone command parameter.
        Err(ScriptError::InvalidExpression { offset, message })
            if message == "expression operand is missing"
                && matches!(scalar.get(offset), Some(b'/' | b','))
                && scalar[..offset].trim_ascii().is_empty() =>
        {
            Ok(0)
        }
        result => result,
    }
}

fn parse_fallback_with_text(source: &[u8], allow_incomplete_comma: bool) -> Result<Node> {
    if source.len() > MAX_EXPRESSION_BYTES {
        return Err(expression_error(0, "expression is too long"));
    }
    // A high byte outside quoted text aborts the expression before any
    // assignment is evaluated. Quoted text remains a numeric zero operand.
    let mut quote = None;
    for &byte in source {
        if let Some(delimiter) = quote {
            if byte == delimiter {
                quote = None;
            }
        } else if matches!(byte, b'"' | b'\'') {
            quote = Some(byte);
        } else if byte >= 0x80 {
            return Ok(Node::Number(0));
        }
    }
    FallbackParser::parse(source, allow_incomplete_comma)
}

pub fn eval_expression_fallback(source: &[u8], state: &mut ExpressionState) -> Result<i32> {
    state.view().evaluate_fallback(source)
}

fn expression_error(offset: usize, message: impl Into<String>) -> ScriptError {
    ScriptError::InvalidExpression { offset, message: message.into() }
}

fn evaluate_root(node: &Node, state: &mut ExpressionView<'_>) -> Result<i32> {
    let value = evaluate(node, state)?.load(state);
    if matches!(node, Node::Unary("+", ..)) {
        Ok(0)
    } else {
        Ok(value)
    }
}

fn evaluate(node: &Node, state: &mut ExpressionView<'_>) -> Result<Value> {
    evaluate_access(node, state, "read")
}

fn evaluate_access(node: &Node, state: &mut ExpressionView<'_>, access: &'static str) -> Result<Value> {
    Ok(match node {
        Node::Number(value) => Value::Number(*value),
        Node::Current => Value::Number(state.current),
        Node::Named(name, index) => {
            let bank = index
                .as_ref()
                .map(|index| evaluate(index, state).map(|value| value.load(state)))
                .transpose()?
                .unwrap_or(0);
            Value::Number(
                state
                    .named
                    .get(name)
                    .and_then(|banks| banks.get(&bank))
                    .copied()
                    .unwrap_or(0),
            )
        }
        Node::Variable(local, index, at) => {
            let index = evaluate(index, state)?.load(state);
            let storage = if *local { &state.local } else { &state.shared };
            if index < 0 || index as usize >= storage.len() {
                let domain = if *local { "local" } else { "shared" };
                return Err(expression_error(*at, format!(
                    "variable index is out of bounds: domain={domain} access={access} index={index} capacity={}",
                    storage.len(),
                )));
            }
            Value::Reference(if *local {
                Place::Local(index as usize)
            } else {
                Place::Shared(index as usize)
            })
        }
        Node::Unary(operator, argument, at) => {
            let access = if matches!(*operator, "++" | "--") { "read/write" } else { "read" };
            let value = evaluate_access(argument, state, access)?;
            let number = value.load(state);
            let result = match *operator {
                "+" => number,
                "-" => number.wrapping_neg(),
                "!" => i32::from(number == 0),
                "~" => !number,
                "++" | "--" => {
                    let Value::Reference(place) = value else {
                        return Err(expression_error(*at, "increment requires a variable"));
                    };
                    let result = number.wrapping_add(if *operator == "++" { 1 } else { -1 });
                    place.put(state, result);
                    result
                }
                _ => unreachable!(),
            };
            Value::Number(result)
        }
        Node::Binary(operator, left, right, at) => {
            let operator = *operator;
            let access = if operator == "=" { "write" }
                else if is_assignment(operator) { "read/write" } else { "read" };
            let left = evaluate_access(left, state, access)?;
            let right = evaluate(right, state)?.load(state);
            if is_assignment(operator) {
                let Value::Reference(place) = left else {
                    return Err(expression_error(*at, "assignment requires a variable"));
                };
                let result = if operator == "=" {
                    right
                } else {
                    binary(
                        &operator[..operator.len() - 1],
                        place.get(state),
                        right,
                        true,
                        *at,
                    )?
                };
                place.put(state, result);
                Value::Number(result)
            } else {
                Value::Number(binary(operator, left.load(state), right, false, *at)?)
            }
        }
        Node::Postfix(increment, argument, at) => {
            let Value::Reference(place) = evaluate_access(argument, state, "read/write")? else {
                return Err(expression_error(*at, "increment requires a variable"));
            };
            let value = place.get(state);
            place.put(state, value.wrapping_add(if *increment { 1 } else { -1 }));
            Value::Number(value)
        }
        Node::NoWrite(left, right) => {
            evaluate(left, state)?;
            if let Some(right) = right {
                evaluate(right, state)?;
            }
            Value::Number(0)
        }
    })
}

fn is_assignment(operator: &str) -> bool {
    matches!(
        operator,
        "=" | "+=" | "-=" | "*=" | "/=" | "%=" | "&=" | "|=" | "^=" | "<<=" | ">>="
    )
}

fn binary(operator: &str, left: i32, right: i32, compound: bool, at: usize) -> Result<i32> {
    Ok(match operator {
        "+" => left.wrapping_add(right),
        "-" => left.wrapping_sub(right),
        "*" => left.wrapping_mul(right),
        "/" | "%" => {
            if right == 0 && !compound {
                0
            } else if right == 0 || (left == i32::MIN && right == -1) {
                return Err(expression_error(at, "integer division failed"));
            } else if operator == "/" {
                left / right
            } else {
                left % right
            }
        }
        "<<" => left.wrapping_shl(right as u32),
        ">>" => left.wrapping_shr(right as u32),
        "<" => i32::from(left < right),
        "<=" => i32::from(left <= right),
        ">" => i32::from(left > right),
        ">=" => i32::from(left >= right),
        "==" => i32::from(left == right),
        "!=" => i32::from(left != right),
        "&" => left & right,
        "^" => left ^ right,
        "|" => left | right,
        "&&" => i32::from(left != 0 && right != 0),
        "||" => i32::from(left != 0 || right != 0),
        _ => return Err(expression_error(at, "unsupported expression operator")),
    })
}

struct Parser<'a> {
    source: &'a [u8],
    position: usize,
    depth: usize,
    nodes: usize,
}

impl Parser<'_> {
    fn count_node(&mut self) -> Result<()> {
        self.nodes += 1;
        if self.nodes > MAX_EXPRESSION_NODES {
            return Err(expression_error(self.position, "too many expression nodes"));
        }
        Ok(())
    }

    fn skip_space(&mut self) {
        while self
            .source
            .get(self.position)
            .is_some_and(u8::is_ascii_whitespace)
        {
            self.position += 1;
        }
    }

    fn take(&mut self, token: &[u8]) -> bool {
        self.skip_space();
        if self
            .source
            .get(self.position..)
            .is_some_and(|source| source.starts_with(token))
        {
            self.position += token.len();
            true
        } else {
            false
        }
    }

    fn expression(&mut self, minimum: u8) -> Result<Node> {
        self.depth += 1;
        if self.depth > MAX_EXPRESSION_DEPTH {
            return Err(expression_error(
                self.position,
                "expression is nested too deeply",
            ));
        }
        let result = (|| {
            let mut left = self.primary()?;
            if minimum <= 12 {
                for operator in ["++", "--"] {
                    if self.take(operator.as_bytes()) {
                        left = if matches!(&left, Node::Unary("+", ..)) {
                            Node::NoWrite(Box::new(left), None)
                        } else {
                            Node::Unary(
                                if operator == "++" { "++" } else { "--" },
                                Box::new(left),
                                self.position - operator.len(),
                            )
                        };
                        break;
                    }
                }
            }
            loop {
                self.skip_space();
                let Some(operator) = self.operator() else {
                    break;
                };
                let precedence = precedence(operator);
                if precedence < minimum {
                    break;
                }
                let at = self.position;
                self.position += operator.len();
                let right = self.expression(if is_assignment(operator) {
                    precedence
                } else {
                    precedence + 1
                })?;
                self.count_node()?;
                left = Node::Binary(operator, Box::new(left), Box::new(right), at);
            }
            Ok(left)
        })();
        self.depth -= 1;
        result
    }

    fn operator(&self) -> Option<&'static str> {
        [
            "<<=", ">>=", "+=", "-=", "*=", "/=", "%=", "&=", "|=", "^=", "==", "!=", "<=", ">=",
            "&&", "||", "<<", ">>", "=", "+", "-", "*", "/", "%", "&", "|", "^", "<", ">",
        ]
        .into_iter()
        .find(|operator| {
            self.source
                .get(self.position..)
                .is_some_and(|source| source.starts_with(operator.as_bytes()))
        })
    }

    fn primary(&mut self) -> Result<Node> {
        self.count_node()?;
        self.skip_space();
        let at = self.position;
        for operator in ["++", "--", "+", "-", "!", "~"] {
            if self.take(operator.as_bytes()) {
                return Ok(Node::Unary(
                    match operator {
                        "++" => "++",
                        "--" => "--",
                        "+" => "+",
                        "-" => "-",
                        "!" => "!",
                        "~" => "~",
                        _ => unreachable!(),
                    },
                    Box::new(self.expression(if operator == "+" { 13 } else { 12 })?),
                    at,
                ));
            }
        }
        if self.take(b"(") {
            let node = self.expression(1)?;
            if !self.take(b")") {
                return Err(expression_error(self.position, "missing right parenthesis"));
            }
            return Ok(node);
        }
        if self.take(b"@") {
            return Ok(Node::Current);
        }
        if let Some(&prefix @ (b'#' | b'$' | b'\\')) = self.source.get(self.position) {
            self.position += 1;
            let index = if self.take(b"(") {
                let node = self.expression(1)?;
                if !self.take(b")") {
                    return Err(expression_error(
                        self.position,
                        "variable index is missing a right parenthesis",
                    ));
                }
                node
            } else if prefix == b'\\'
                && self.source.get(self.position)
                    .is_some_and(|byte| byte.is_ascii_alphabetic() || *byte == b'_')
            {
                self.primary()?
            } else {
                Node::Number(self.number(false)?)
            };
            return Ok(Node::Variable(prefix == b'\\', Box::new(index), at));
        }
        if self
            .source
            .get(self.position)
            .is_some_and(|byte| byte.is_ascii_alphabetic() || *byte == b'_')
        {
            let start = self.position;
            while self
                .source
                .get(self.position)
                .is_some_and(|byte| byte.is_ascii_alphanumeric() || *byte == b'_')
            {
                self.position += 1;
            }
            let name = String::from_utf8(self.source[start..self.position].to_vec())
                .map_err(|_| expression_error(start, "identifier is not ASCII"))?;
            let bank = if self.take(b"[") {
                let index = self.expression(1)?;
                if !self.take(b"]") {
                    return Err(expression_error(
                        self.position,
                        "named value index is missing a right bracket",
                    ));
                }
                Some(Box::new(index))
            } else {
                None
            };
            return Ok(Node::Named(name, bank));
        }
        Ok(Node::Number(self.number(true)?))
    }

    fn number(&mut self, allow_hex: bool) -> Result<i32> {
        self.skip_space();
        let start = self.position;
        let radix = if allow_hex
            && self
                .source
                .get(self.position..)
                .is_some_and(|source| source.starts_with(b"0x") || source.starts_with(b"0X"))
        {
            self.position += 2;
            16
        } else {
            10
        };
        let digits = self.position;
        let mut value = 0u32;
        while let Some(&byte) = self.source.get(self.position) {
            let Some(digit) = (byte as char).to_digit(radix) else {
                break;
            };
            value = value.wrapping_mul(radix).wrapping_add(digit);
            self.position += 1;
        }
        if self.position == digits {
            return Err(expression_error(start, "expected an integer or variable"));
        }
        Ok(value as i32)
    }
}

fn precedence(operator: &str) -> u8 {
    match operator {
        "=" | "+=" | "-=" | "*=" | "/=" | "%=" | "&=" | "|=" | "^=" | "<<=" | ">>=" => 1,
        "||" => 2,
        "&&" => 3,
        "|" => 4,
        "^" => 5,
        "&" => 6,
        "==" | "!=" => 7,
        "<" | ">" | "<=" | ">=" => 8,
        "<<" | ">>" => 9,
        "+" | "-" => 10,
        "*" | "/" | "%" => 11,
        _ => unreachable!(),
    }
}

#[derive(Clone, Copy)]
enum FallbackOperator {
    Binary(&'static str),
    Unary(&'static str),
    Increment(bool, bool),
    Variable(bool),
    Open(bool),
}

impl FallbackOperator {
    fn priority(self) -> (i32, i32) {
        match self {
            Self::Binary(operator) => match operator {
                "*" | "/" | "%" => (27, 26),
                "+" | "-" => (25, 24),
                "<<" | ">>" => (23, 22),
                "<" | "<=" | ">" | ">=" => (21, 20),
                "==" | "!=" => (19, 18),
                "&" => (17, 16),
                "^" => (15, 14),
                "|" => (13, 12),
                "&&" => (11, 10),
                "||" => (9, 8),
                operator if is_assignment(operator) => (4, 5),
                _ => (0, 0),
            },
            Self::Unary("~") => (0, 29),
            Self::Unary(_) | Self::Increment(_, true) => (28, 29),
            Self::Increment(_, false) => (29, 28),
            Self::Variable(_) => (30, 31),
            Self::Open(_) => (0, 33),
        }
    }
}

#[derive(Clone, Copy)]
enum Previous {
    Operator,
    Name,
    Value,
    Closing,
}

struct FallbackParser;

impl FallbackParser {
    fn parse(source: &[u8], allow_incomplete_comma: bool) -> Result<Node> {
        let mut cursor = 0;
        let mut values = Vec::new();
        let mut operators = Vec::<(FallbackOperator, usize)>::new();
        let mut previous = Previous::Operator;
        let mut nodes = 0;
        while cursor < source.len() {
            if source[cursor].is_ascii_whitespace() {
                cursor += 1;
                continue;
            }
            nodes += 1;
            if nodes > MAX_EXPRESSION_NODES {
                return Err(expression_error(cursor, "too many expression nodes"));
            }
            let at = cursor;
            let byte = source[cursor];
            if allow_incomplete_comma && matches!(byte, b',' | b')') {
                // Supply the missing operand inside its group so comma still
                // produces zero and surrounding arithmetic can use that result.
                let previous_byte = source[..at].trim_ascii_end().last();
                if matches!((byte, previous_byte), (b',', None | Some(b'(')) | (b')', Some(b','))) {
                    values.push(Node::Number(0));
                }
            }
            if byte.is_ascii_digit() {
                let mut parser = Parser {
                    source,
                    position: cursor,
                    depth: 0,
                    nodes: 0,
                };
                values.push(Node::Number(parser.number(true)?));
                cursor = parser.position;
                previous = Previous::Value;
                continue;
            }
            if byte.is_ascii_alphabetic() || byte == b'_' {
                cursor += 1;
                while source
                    .get(cursor)
                    .is_some_and(|byte| byte.is_ascii_alphanumeric() || *byte == b'_')
                {
                    cursor += 1;
                }
                let name = String::from_utf8(source[at..cursor].to_vec())
                    .map_err(|_| expression_error(at, "identifier is not ASCII"))?;
                values.push(Node::Named(name, None));
                previous = Previous::Name;
                continue;
            }
            if matches!(byte, b'"' | b'\'') {
                cursor += 1;
                while source.get(cursor).is_some_and(|&value| value != byte) {
                    cursor += 1;
                }
                if cursor == source.len() {
                    return Err(expression_error(at, "string literal is not terminated"));
                }
                cursor += 1;
                values.push(Node::Number(0));
                previous = Previous::Value;
                continue;
            }
            if byte == b'@' {
                values.push(Node::Current);
                cursor += 1;
                previous = Previous::Value;
                continue;
            }
            if matches!(byte, b'#' | b'$' | b'\\') {
                cursor += 1;
                operators.push((FallbackOperator::Variable(byte == b'\\'), at));
                previous = Previous::Operator;
                continue;
            }
            if matches!(byte, b')' | b']') {
                let indexed = byte == b']';
                loop {
                    let (operator, position) = operators
                        .pop()
                        .ok_or_else(|| expression_error(at, UNMATCHED_BRACKET))?;
                    if let FallbackOperator::Open(is_index) = operator {
                        if is_index != indexed {
                            return Err(expression_error(at, UNMATCHED_BRACKET));
                        }
                        break;
                    }
                    Self::reduce(operator, position, &mut values)?;
                }
                if indexed {
                    let bank = values
                        .pop()
                        .ok_or_else(|| expression_error(at, "missing index expression"))?;
                    match values.last_mut() {
                        Some(Node::Named(_, target)) => *target = Some(Box::new(bank)),
                        Some(Node::Number(_)) => {}
                        _ => return Err(expression_error(at, "indexed target is unsupported")),
                    }
                }
                cursor += 1;
                previous = Previous::Closing;
                continue;
            }
            let operator = match byte {
                b'(' | b'[' => {
                    cursor += 1;
                    FallbackOperator::Open(byte == b'[')
                }
                _ => {
                    let text = [
                        "<<=", ">>=", "++", "--", "+=", "-=", "*=", "/=", "%=", "&=", "|=", "^=",
                        "==", "!=", "<=", ">=", "&&", "||", "<<", ">>", "=", "+", "-", "*", "/",
                        "%", "&", "|", "^", "<", ">", "!", "~", ",", ".", "?", ":",
                    ]
                    .into_iter()
                    .find(|text| source[cursor..].starts_with(text.as_bytes()))
                    .ok_or_else(|| expression_error(at, "unsupported expression token"))?;
                    cursor += text.len();
                    match text {
                        "++" | "--" => FallbackOperator::Increment(
                            text == "++",
                            matches!(previous, Previous::Name | Previous::Closing),
                        ),
                        "+" | "-" if matches!(previous, Previous::Operator) => {
                            FallbackOperator::Unary(text)
                        }
                        "!" | "~" => FallbackOperator::Unary(text),
                        _ => FallbackOperator::Binary(text),
                    }
                }
            };
            while operators.last().is_some_and(|(top, _)| {
                !matches!(top, FallbackOperator::Open(_))
                    && top.priority().0 >= operator.priority().1
            }) {
                let (top, position) = operators.pop().unwrap();
                Self::reduce(top, position, &mut values)?;
            }
            operators.push((operator, at));
            previous = Previous::Operator;
        }
        if allow_incomplete_comma && source.trim_ascii_end().last() == Some(&b',') {
            values.push(Node::Number(0));
        }
        while let Some((operator, at)) = operators.pop() {
            if matches!(operator, FallbackOperator::Open(_)) {
                return Err(expression_error(at, UNMATCHED_BRACKET));
            }
            Self::reduce(operator, at, &mut values)?;
        }
        Ok(values.pop().unwrap_or(Node::Number(0)))
    }

    fn reduce(operator: FallbackOperator, at: usize, values: &mut Vec<Node>) -> Result<()> {
        let right = values
            .pop()
            .ok_or_else(|| expression_error(at, "expression operand is missing"))?;
        let node = match operator {
            FallbackOperator::Variable(local) => Node::Variable(local, Box::new(right), at),
            FallbackOperator::Unary(operator) => Node::Unary(operator, Box::new(right), at),
            FallbackOperator::Increment(increment, postfix) => {
                if !matches!(right, Node::Variable(..)) {
                    Node::NoWrite(Box::new(right), None)
                } else if postfix {
                    Node::Postfix(increment, Box::new(right), at)
                } else {
                    Node::Unary(if increment { "++" } else { "--" }, Box::new(right), at)
                }
            }
            FallbackOperator::Binary(operator) => {
                let left = values
                    .pop()
                    .ok_or_else(|| expression_error(at, "expression operand is missing"))?;
                if matches!(operator, "," | "." | "?" | ":") {
                    Node::Number(0)
                } else if is_assignment(operator) && !matches!(left, Node::Variable(..)) {
                    Node::NoWrite(Box::new(left), Some(Box::new(right)))
                } else {
                    Node::Binary(operator, Box::new(left), Box::new(right), at)
                }
            }
            FallbackOperator::Open(_) => unreachable!(),
        };
        values.push(node);
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cached_syntax_repeats_side_effects_and_keeps_parser_modes_separate() {
        let mut state = ExpressionState::new(4);
        for expected in 1..=8 {
            assert_eq!(eval_expression(b"++#0", &mut state).unwrap(), expected);
        }
        let mut reference = state.clone();
        for _ in 0..8 {
            let expected = evaluate_root(&parse_fallback_with_text(b"#1=#1+3", false).unwrap(), &mut reference.view()).unwrap();
            assert_eq!(eval_expression_parameter(b"#1=#1+3", &mut state).unwrap(), expected);
        }
        assert_eq!(state, reference);
        assert_eq!(eval_kcs_expression_parameter(b"7+($0=6, )*2", &mut state).unwrap(), 7);
        assert!(eval_expression_parameter(b"7+($0=6, )*2", &mut state).is_err());
        assert_eq!(eval_kcs_expression_parameter(b"7+($0=6, )*2", &mut state).unwrap(), 7);
    }

    #[test]
    fn expression_view_writes_signed_values_into_borrowed_vm_words() {
        let mut shared = [u32::MAX, 0];
        let mut local = [0];
        let named = BTreeMap::new();
        let mut view = ExpressionView::from_shared_words(&mut shared, &mut local, &named, 0);
        assert_eq!(view.evaluate(b"#0").unwrap(), -1);
        assert_eq!(view.evaluate_kcs_parameter(b"#1=#0-6").unwrap(), -7);
        assert_eq!(shared, [u32::MAX, (-7i32) as u32]);
    }

    #[test]
    fn expression_syntax_cache_has_bounded_entries_and_storage() {
        let mut cache = ExpressionCache::default();
        for value in 0..EXPRESSION_CACHE_ENTRIES * 4 {
            cache.insert(0, value.to_string().as_bytes(), Arc::new(Node::Number(value as i32)));
            assert!(cache.insertion_order.len() <= EXPRESSION_CACHE_ENTRIES);
            assert!(cache.bytes <= EXPRESSION_CACHE_BYTES);
        }
        assert!(!cache.modes[0].contains_key(b"0".as_slice()));
        assert_eq!(cache.modes.iter().map(HashMap::len).sum::<usize>(), EXPRESSION_CACHE_ENTRIES);
        let before = cache.insertion_order.len();
        cache.insert(1, &vec![b'1'; EXPRESSION_CACHE_BYTES], Arc::new(Node::Number(1)));
        assert_eq!(cache.insertion_order.len(), before);
    }

    #[test]
    fn expression_preserves_assignment_target_and_precedence() {
        let mut state = ExpressionState::new(4);
        assert_eq!(eval_expression(b"#0=1+#0++", &mut state).unwrap(), 2);
        assert_eq!(state.shared[0], 2);
        assert_eq!(eval_expression(b"1||(++#1)", &mut state).unwrap(), 1);
        assert_eq!(state.shared[1], 1);
        assert_eq!(eval_expression(b"0x10>>2", &mut state).unwrap(), 4);
    }

    #[test]
    fn fes_local_access_accepts_a_named_index_like_the_original_evaluator() {
        let mut state = ExpressionState::new(1);
        state.local[0] = 77;
        assert_eq!(eval_expression(br"\b_pos", &mut state).unwrap(), 77);
        assert_eq!(eval_expression_fallback(br"\b_pos = 17", &mut state).unwrap(), 17);
        assert_eq!(eval_expression(br"2+\b_pos", &mut state).unwrap(), 19);
        state.named.entry("slot".into()).or_default().insert(0, 4);
        state.local[4] = 23;
        assert_eq!(eval_expression(br"\slot*2", &mut state).unwrap(), 46);
    }

    #[test]
    fn expression_reports_invalid_indices_and_division() {
        let mut state = ExpressionState::new(1);
        assert!(matches!(
            eval_expression(b"#2", &mut state),
            Err(ScriptError::InvalidExpression { .. })
        ));
        assert!(matches!(
            eval_expression(b"#0/=0", &mut state),
            Err(ScriptError::InvalidExpression { .. })
        ));
        state.shared[0] = 5;
        assert_eq!(eval_expression_parameter(b"(#0=2)+\x81\x40", &mut state).unwrap(), 0);
        assert_eq!(state.shared[0], 5);
        assert_eq!(eval_expression_parameter(b"\"\x81\x40\"+7%", &mut state).unwrap(), 7);
        assert_eq!(eval_expression_parameter(b"1+(2 3)", &mut state).unwrap(), 5);
        assert!(eval_expression(b"1+(2 3)", &mut state).is_err());
    }

    #[test]
    fn parameter_expression_preserves_standalone_percent_identifier_result() {
        let mut state = ExpressionState::new(1);
        state.current = 42;
        state.shared[0] = 9;
        state.named.entry("mes_off".into()).or_default().insert(0, 11);
        let original = state.clone();

        assert_eq!(eval_expression_parameter(b"%mes_off", &mut state).unwrap(), 0);
        assert_eq!(eval_expression_parameter(b" %unknown \t", &mut state).unwrap(), 0);
        assert_eq!(state, original);
        assert_eq!(eval_expression_parameter(b"11%4", &mut state).unwrap(), 3);
        assert!(eval_expression_parameter(b"%mes_off)", &mut state).is_err());
        assert!(eval_expression(b"%mes_off", &mut state).is_err());
    }

    #[test]
    fn fallback_keeps_only_the_final_expression_result() {
        let mut state = ExpressionState::new(2);
        state.shared[0] = 7;
        state.shared[1] = 11;
        assert_eq!(
            eval_expression_fallback(b"missing ($0+=1) ($1+=2)", &mut state).unwrap(),
            13
        );
        assert_eq!(state.shared, [7, 13]);
    }

    #[test]
    fn kcs_expression_parameters_return_zero_for_unmatched_brackets() {
        let mut state = ExpressionState::new(1);
        for fragment in [b"[2".as_slice(), b"3]", b"(2", b"2)", b"($0=7"] {
            assert_eq!(eval_kcs_expression_parameter(fragment, &mut state).unwrap(), 0);
            assert!(eval_expression_parameter(fragment, &mut state).is_err());
        }
        assert_eq!(state.shared[0], 0);
        assert_eq!(eval_kcs_expression_parameter(b"(2+3)", &mut state).unwrap(), 5);
        assert!(eval_kcs_expression_parameter(b"$1", &mut state).is_err());
    }

    #[test]
    fn kcs_expression_parameters_tolerate_division_without_a_left_operand() {
        let mut state = ExpressionState::new(1);
        for parameter in [b"/s".as_slice(), b"/1", b" /s"] {
            assert_eq!(eval_kcs_expression_parameter(parameter, &mut state).unwrap(), 0);
            assert!(eval_expression_parameter(parameter, &mut state).is_err());
        }
        assert_eq!(state.shared[0], 0);
        assert_eq!(eval_kcs_expression_parameter(b"4/2", &mut state).unwrap(), 2);
    }

    #[test]
    fn kcs_empty_equality_condition_is_false_for_both_rhs_values() {
        let mut state = ExpressionState::new(1);
        for parameter in [b"  == 1 ".as_slice(), b"  == 0 ", b"(  == 1 )", b"(  == 0 )", b"0 =="] {
            assert!(matches!(eval_kcs_expression_parameter(parameter, &mut state), Ok(0)), "{parameter:?}");
            assert!(eval_expression_parameter(parameter, &mut state).is_err());
        }
        assert_eq!(eval_kcs_expression_parameter(b"0 == 0", &mut state).unwrap(), 1);
    }

    #[test]
    fn kcs_expression_parameters_accept_incomplete_comma_fragments() {
        let mut state = ExpressionState::new(1);
        for parameter in [
            b",1".as_slice(), b",", b" ,1+2", b",($0=7)", b",,1", b"3,", b"3, %", b"($0=7),",
        ] {
            assert_eq!(eval_kcs_expression_parameter(parameter, &mut state).unwrap(), 0);
            assert!(eval_expression_parameter(parameter, &mut state).is_err());
        }
        for (parameter, expected) in [
            (b"(,1)*1080/720".as_slice(), 0),
            (b"2+( ,1)*1080/720", 2),
            (b"7+($0=6, )*2", 7),
            (b"1+(,)+2", 3),
        ] {
            assert_eq!(eval_kcs_expression_parameter(parameter, &mut state).unwrap(), expected);
            assert!(eval_expression_parameter(parameter, &mut state).is_err());
        }
        assert_eq!(state.shared[0], 0);
    }

    #[test]
    fn kcs_expression_parameters_accept_standalone_channel_lists() {
        let mut state = ExpressionState::new(1);
        state.shared[0] = 9;
        state.named.entry("channel".into()).or_default().insert(1, 7);
        let original = state.clone();

        for selector in [b"[0,1]".as_slice(), b" [2, -3, +4]%"] {
            assert_eq!(eval_kcs_expression_parameter(selector, &mut state).unwrap(), 0);
        }
        assert!(eval_kcs_expression_parameter(b"[0,]", &mut state).is_err());
        assert!(eval_expression_parameter(b"[0,1]", &mut state).is_err());
        assert_eq!(eval_kcs_expression_parameter(b"channel[1]", &mut state).unwrap(), 7);
        assert_eq!(state, original);
    }
}
