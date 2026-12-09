//! Recording through pliron's `ParseListener`, with error recovery on the
//! text ([`crate::recover`]): after a parse error the text is edited so
//! that the error goes away, and parsed again.
//!
//! The events are converted to the ones pliron-lsp's instrumentation patch
//! records for older plirons, so that the rest of the engine sees no
//! difference: name spans are computed from the name's start and length,
//! uses of forward references are pointed at their definitions, and
//! operations that only stand in for statements that did not parse are
//! removed again (their results become undefined values, like the patch's
//! placeholders).

use std::collections::{HashMap, HashSet};

use pliron::basic_block::BasicBlock;
use pliron::builtin::op_interfaces::OneResultInterface;
use pliron::builtin::ops::ForwardRefOp;
use pliron::builtin::types::UnitType;
use pliron::combine::Parser;
use pliron::combine::easy;
use pliron::combine::stream::position::SourcePosition;
use pliron::context::{Context, Ptr};
use pliron::derive::pliron_op;
use pliron::identifier::Identifier;
use pliron::irfmt::parsers::{process_parsed_ssa_defs, spaced};
use pliron::linked_list::ContainsLinkedList;
use pliron::location::{Location, Source};
use pliron::op::{Op, OpObj};
use pliron::operation::Operation;
use pliron::parsable::{
    IntoParseResult, Parsable, ParseEvent, ParseListener, ParseResult, ParserNameTrackerError,
    State, StateStream, UnresolvedReference, state_stream_from_iterator,
};
use pliron::printable::{self, Printable};
use pliron::region::Region;
use pliron::result::Result;
use pliron::r#type::TypeHandle;
use pliron::value::{DefiningEntity, Value};

use crate::recover::{self, FailedParse, Failure, Text};

/// Give up recovering after this many errors.
const MAX_RECOVERIES: usize = 100;

/// Options of [`parse_recorded`].
#[derive(Clone, Copy, Debug)]
pub(crate) struct RecordOptions {
    /// Recover from errors and report all of them.
    pub recover: bool,
    /// Keep the positions of operations and blocks in the text as their
    /// locations, instead of the locations of the `outlined_attributes:`
    /// section.
    pub keep_parsed_locations: bool,
}

/// A recorded parse event. Positions are 1-based lines and columns counted
/// in characters; `end` positions are exclusive.
#[derive(Clone, Debug)]
pub(crate) enum Event {
    Op {
        op: Ptr<Operation>,
        start: SourcePosition,
        opid_start: SourcePosition,
        opid_end: SourcePosition,
        end: SourcePosition,
    },
    /// Not recorded: errors are reported in [`Recording::errors`].
    #[allow(dead_code)]
    OpError {
        start: SourcePosition,
        end: SourcePosition,
    },
    ResultDef {
        value: Value,
        start: SourcePosition,
        end: SourcePosition,
    },
    OperandUse {
        value: Value,
        start: SourcePosition,
        end: SourcePosition,
    },
    SuccessorUse {
        block: Ptr<BasicBlock>,
        start: SourcePosition,
        end: SourcePosition,
    },
    BlockLabel {
        block: Ptr<BasicBlock>,
        start: SourcePosition,
        end: SourcePosition,
    },
    BlockArgDef {
        value: Value,
        start: SourcePosition,
        end: SourcePosition,
    },
    Type {
        ty: TypeHandle,
        start: SourcePosition,
        id_end: SourcePosition,
        end: SourcePosition,
    },
    Attr {
        start: SourcePosition,
        id_end: SourcePosition,
        end: SourcePosition,
    },
    AttrKey {
        start: SourcePosition,
        end: SourcePosition,
    },
    Keyword {
        start: SourcePosition,
        end: SourcePosition,
    },
    /// What a hand-written parser marked with `pliron_lsp_api::token!`.
    #[cfg_attr(not(feature = "hooks"), allow(dead_code))]
    Token {
        kind: &'static str,
        start: SourcePosition,
        end: SourcePosition,
    },
    /// `{` .. `}`; `close` is the position of the `}`, `None` if the region
    /// is not closed.
    Region {
        #[allow(dead_code)]
        region: Option<Ptr<Region>>,
        open: SourcePosition,
        close: Option<SourcePosition>,
    },
}

#[derive(Clone, Debug)]
pub(crate) struct RecordedError {
    pub pos: SourcePosition,
    pub message: String,
}

#[derive(Debug, Default)]
pub(crate) struct Recording {
    pub events: Vec<Event>,
    pub errors: Vec<RecordedError>,
}

/// Stands in for a statement that does not parse: it has the statement's
/// result names, and parses nothing else (the rest of the statement is
/// blanked). Removed from the IR after parsing.
#[pliron_op(name = "lsp.x", verifier = "succ")]
pub struct PlaceholderOp;

impl Printable for PlaceholderOp {
    fn fmt(
        &self,
        _: &Context,
        _: &printable::State,
        f: &mut core::fmt::Formatter<'_>,
    ) -> core::fmt::Result {
        write!(f, "{}", recover::PLACEHOLDER_OP)
    }
}

impl Parsable for PlaceholderOp {
    type Arg = Vec<(Identifier, Location)>;
    type Parsed = OpObj;

    fn parse<'a>(state_stream: &mut StateStream<'a>, results: Self::Arg) -> ParseResult<'a, OpObj> {
        let ctx = &mut *state_stream.state.ctx;
        let ty: TypeHandle = UnitType::get(ctx).into();
        let op = Operation::new(
            ctx,
            Self::get_concrete_op_info(),
            vec![ty; results.len()],
            vec![],
            vec![],
            0,
        );
        process_parsed_ssa_defs(state_stream, &results, op)?;
        Ok(OpObj::new(PlaceholderOp { op })).into_parse_result()
    }
}

type ParseErrors = easy::Errors<char, char, SourcePosition>;

struct Attempt {
    result: std::result::Result<Ptr<Operation>, ParseErrors>,
    events: Vec<ParseEvent>,
    tokens: Vec<(&'static str, SourcePosition, SourcePosition)>,
}

struct Collect<'l>(&'l mut Vec<ParseEvent>);

impl ParseListener for Collect<'_> {
    fn event(&mut self, _: &Context, event: ParseEvent) {
        self.0.push(event);
    }
}

fn parse_once(ctx: &mut Context, text: &str) -> Attempt {
    let mut events = Vec::new();
    let (result, tokens) = {
        let mut state = State::new(ctx, Source::InMemory);
        state.listener = Some(Box::new(Collect(&mut events)));
        let mut stream = state_stream_from_iterator(text.chars(), state);
        let result = spaced(Operation::top_level_parser())
            .parse_stream(&mut stream)
            .into_result()
            .map(|(op, _)| op)
            .map_err(|e| e.into_inner().error);
        (result, take_tokens(&mut stream.state))
    };
    Attempt {
        result,
        events,
        tokens,
    }
}

/// What dialects marked with `pliron_lsp_api::token!` during a parse.
#[cfg(feature = "hooks")]
fn take_tokens(state: &mut State) -> Vec<(&'static str, SourcePosition, SourcePosition)> {
    use pliron_lsp_api::__private::{TOKENS_KEY, Tokens};
    let Ok(key) = Identifier::try_from(TOKENS_KEY) else {
        return Vec::new();
    };
    let Some(tokens) = state
        .aux_data
        .remove(&key)
        .and_then(|t| t.downcast::<Tokens>().ok())
    else {
        return Vec::new();
    };
    let pos = |line, column| SourcePosition { line, column };
    tokens
        .0
        .iter()
        .map(|(kind, [l0, c0, l1, c1])| (*kind, pos(*l0, *c0), pos(*l1, *c1)))
        .collect()
}

#[cfg(not(feature = "hooks"))]
fn take_tokens(_: &mut State) -> Vec<(&'static str, SourcePosition, SourcePosition)> {
    Vec::new()
}

/// A combine error as (position, message), without combine's and pliron's
/// position prefixes.
fn describe_error(err: &ParseErrors) -> (SourcePosition, String) {
    let pos = err.position;
    let mut msg = err.to_string();
    // combine prefixes "Parse error at line: L, column: C"; drop it.
    if let Some(rest) = msg.strip_prefix("Parse error at ")
        && let Some(nl) = rest.find('\n')
    {
        msg = rest[nl + 1..].trim().to_string();
    }
    let msg = msg
        .lines()
        .filter(|l| !l.trim().is_empty())
        .map(|l| l.trim())
        .collect::<Vec<_>>()
        .join("\n");
    // pliron errors carry their own location prefix.
    let msg = match msg.find("] ") {
        Some(i) if msg.starts_with("[<in-memory>") => msg[i + 2..].to_string(),
        _ => msg,
    };
    (pos, msg)
}

/// The name of pliron's "not resolved" error, if that is the error.
fn unresolved_name(err: &ParseErrors) -> Option<Identifier> {
    err.errors.iter().find_map(|e| match e {
        easy::Error::Other(o) => (**o)
            .downcast_ref::<UnresolvedReference>()
            .map(|u| u.0.clone()),
        _ => None,
    })
}

/// Is the error a name defined twice?
fn defined_twice(err: &ParseErrors) -> bool {
    err.errors.iter().any(|e| match e {
        easy::Error::Other(o) => matches!(
            (**o).downcast_ref::<ParserNameTrackerError>(),
            Some(ParserNameTrackerError::MultipleDefinitions(_))
        ),
        _ => false,
    })
}

fn src_pos(loc: &Location) -> Option<SourcePosition> {
    match loc {
        Location::SrcPos { pos, .. } => Some(*pos),
        _ => None,
    }
}

fn offset(text: &Text, pos: SourcePosition) -> usize {
    text.offset(pos.line, pos.column)
}

/// The uses of undefined names of the region that pliron left with an
/// "unresolved" error at `at`: the uses after `at` whose forward
/// references no definition replaced. pliron reports one name; a name of
/// an SSA scope means that the region's scope ends there (its other
/// undefined names and labels are errors too), a block label only that the
/// region's labels are complete.
fn unresolved_uses(
    text: &Text,
    events: &[ParseEvent],
    at: usize,
    reported: &Identifier,
) -> Vec<(usize, usize, bool, String)> {
    let mut values = HashSet::new();
    let mut blocks = HashSet::new();
    for e in events {
        match e {
            ParseEvent::ValueDef {
                value, replaced, ..
            } => {
                values.insert(*value);
                values.extend(*replaced);
            }
            ParseEvent::BlockDef {
                block, replaced, ..
            } => {
                blocks.insert(*block);
                blocks.extend(*replaced);
            }
            _ => {}
        }
    }
    let mut uses = Vec::new();
    for e in events {
        let (name, is_label) = match e {
            ParseEvent::ValueUse { value, name } if !values.contains(value) => (name, false),
            ParseEvent::BlockUse { block, name } if !blocks.contains(block) => (name, true),
            _ => continue,
        };
        let Some(pos) = src_pos(&name.1) else {
            continue;
        };
        let o = offset(text, pos);
        if o >= at {
            let n = name.0.to_string();
            let len = n.chars().count() + usize::from(is_label);
            uses.push((o, len, is_label, n));
        }
    }
    let scope_ends = uses
        .iter()
        .any(|(_, _, is_label, n)| !is_label && *n == reported.to_string());
    uses.retain(|(_, _, is_label, n)| scope_ends || (*is_label && *n == reported.to_string()));
    uses.sort();
    uses.dedup();
    uses
}

/// pliron parses the `outlined_attributes:` section even when the top-level
/// operation failed, and then reports that section's error (where parsing
/// stopped) instead of the real one. Without outline markers (`!N`) in the
/// operations nothing is outlined, and pliron reports the real error: parse
/// a copy without them. Returns the error and, if it is the copy's, the
/// copy's events.
fn unmask_outline_error(text: &Text, err: ParseErrors) -> (ParseErrors, Option<Vec<ParseEvent>>) {
    let (pos, message) = describe_error(&err);
    let section = recover::outlined_section(&text.chars);
    let masked = message.starts_with("Error parsing outline entries")
        || message.starts_with("No operation or block found for outline index");
    // Without a section, pliron complains that it is missing.
    if !masked || (section < text.len() && offset(text, pos) >= section) {
        return (err, None);
    }
    // Outline markers are `!` and a number (pliron-llvm's metadata starts
    // with `!"` or `!{`); they are blanked outside string literals.
    let mut c = text.chars.clone();
    let mut i = 0;
    while i < section {
        match c[i] {
            '"' => {
                i += 1;
                while i < section && c[i] != '"' {
                    i += if c[i] == '\\' { 2 } else { 1 };
                }
            }
            '!' if c.get(i + 1).is_some_and(|d| d.is_ascii_digit()) => {
                c[i] = ' ';
                while c.get(i + 1).is_some_and(|d| d.is_ascii_digit()) {
                    i += 1;
                    c[i] = ' ';
                }
            }
            _ => {}
        }
        i += 1;
    }
    let mut ctx = Context::new();
    let copy = parse_once(&mut ctx, &c.iter().collect::<String>());
    match copy.result {
        Err(real) if offset(text, real.position) <= offset(text, pos) => (real, Some(copy.events)),
        _ => (err, None),
    }
}

/// Spans of what recovery blanked, from the parses before: its operations,
/// keywords, types, attributes and regions keep their spans (the
/// operations of a parse that failed stay in the context, outside the
/// final IR), and its uses of names are matched with the final IR by where
/// the names are defined (positions are the same in every parse).
#[derive(Default)]
struct Carried {
    events: Vec<Event>,
    uses: Vec<CarriedUse>,
}

struct CarriedUse {
    start: SourcePosition,
    /// In characters, with the `^` of a label.
    len: usize,
    is_label: bool,
    name: String,
    /// Where the name is defined (an offset), if the parse knew.
    def: Option<usize>,
}

impl Carried {
    /// Keep what `plan` blanks of a failed parse.
    fn keep(
        &mut self,
        ctx: &Context,
        events: Vec<ParseEvent>,
        tokens: Vec<(&'static str, SourcePosition, SourcePosition)>,
        text: &Text,
        original_len: usize,
        blanked: &HashSet<usize>,
    ) {
        let inside = |pos: SourcePosition| blanked.contains(&offset(text, pos));
        let pos_of = |name: &(Identifier, Location)| src_pos(&name.1).map(|p| offset(text, p));
        let mut defs = HashMap::new();
        let mut block_defs = HashMap::new();
        for e in &events {
            match e {
                ParseEvent::ValueDef {
                    value,
                    name,
                    replaced,
                } => {
                    if let Some(at) = pos_of(name) {
                        defs.insert(*value, at);
                        if let Some(r) = replaced {
                            defs.insert(*r, at);
                        }
                    }
                }
                ParseEvent::BlockDef {
                    block,
                    name,
                    replaced,
                } => {
                    if let Some(at) = pos_of(name) {
                        block_defs.insert(*block, at);
                        if let Some(r) = replaced {
                            block_defs.insert(*r, at);
                        }
                    }
                }
                _ => {}
            }
        }
        let mut lexical = Vec::new();
        let mut keep_use = |name: &(Identifier, Location), is_label: bool, def: Option<usize>| {
            let Some(start) = src_pos(&name.1).filter(|p| inside(*p)) else {
                return;
            };
            let n = name.0.to_string();
            self.uses.push(CarriedUse {
                start,
                len: n.chars().count() + usize::from(is_label),
                is_label,
                name: n,
                def,
            });
        };
        for e in events {
            match &e {
                ParseEvent::Type { span, .. }
                | ParseEvent::Attr { span, .. }
                | ParseEvent::AttrKey(span)
                | ParseEvent::Literal(span) => {
                    if inside(span.start) {
                        lexical.push(e);
                    }
                }
                ParseEvent::Op { op, id_span, .. } => {
                    if inside(id_span.start)
                        && Operation::get_opid(*op, ctx) != PlaceholderOp::get_opid_static()
                    {
                        lexical.push(e);
                    }
                }
                ParseEvent::Region { span, .. } => {
                    let s = offset(text, span.start);
                    let open = (s..text.len()).find(|i| !text.chars[*i].is_whitespace());
                    if open.is_some_and(|o| blanked.contains(&o)) {
                        lexical.push(e);
                    }
                }
                ParseEvent::ValueUse { value, name } => {
                    keep_use(name, false, defs.get(value).copied());
                }
                ParseEvent::BlockUse { block, name } => {
                    keep_use(name, true, block_defs.get(block).copied());
                }
                _ => {}
            }
        }
        let tokens = tokens.into_iter().filter(|(_, s, _)| inside(*s)).collect();
        // Their ends are not trimmed: the text after them is blanked too.
        self.events.extend(convert(
            lexical,
            tokens,
            text,
            original_len,
            &HashSet::new(),
            &HashMap::new(),
            None,
        ));
    }

    /// The spans, with uses resolved against the final events (`events`,
    /// already converted).
    fn into_events(self, ctx: &mut Context, text: &Text, events: &[Event]) -> Vec<Event> {
        if self.uses.is_empty() {
            return self.events;
        }
        let mut values: HashMap<usize, Value> = HashMap::new();
        let mut blocks: HashMap<usize, Ptr<BasicBlock>> = HashMap::new();
        let mut value_names: HashMap<String, Vec<Value>> = HashMap::new();
        let mut block_names: HashMap<String, Vec<Ptr<BasicBlock>>> = HashMap::new();
        let word = |start: SourcePosition, end: SourcePosition| -> String {
            let (s, e) = (offset(text, start), offset(text, end));
            text.chars[s..e].iter().collect()
        };
        for e in events {
            match e {
                Event::ResultDef { value, start, end }
                | Event::BlockArgDef { value, start, end } => {
                    values.insert(offset(text, *start), *value);
                    value_names
                        .entry(word(*start, *end))
                        .or_default()
                        .push(*value);
                }
                Event::BlockLabel { block, start, end } => {
                    blocks.insert(offset(text, *start), *block);
                    let label = word(*start, *end);
                    block_names
                        .entry(label.trim_start_matches('^').to_string())
                        .or_default()
                        .push(*block);
                }
                _ => {}
            }
        }
        let mut undefined: HashMap<String, Value> = HashMap::new();
        let mut out = self.events;
        for u in self.uses {
            let end = SourcePosition {
                line: u.start.line,
                column: u.start.column + u.len as i32,
            };
            if u.is_label {
                let block = match u.def {
                    Some(at) => blocks.get(&at).copied(),
                    None => match block_names.get(&u.name).map(Vec::as_slice) {
                        Some([b]) => Some(*b),
                        _ => None,
                    },
                };
                if let Some(block) = block {
                    out.push(Event::SuccessorUse {
                        block,
                        start: u.start,
                        end,
                    });
                }
                continue;
            }
            let value = match u.def {
                Some(at) => values.get(&at).copied(),
                None => match value_names.get(&u.name).map(Vec::as_slice) {
                    Some([v]) => Some(*v),
                    // Not defined anywhere: an undefined value, like the
                    // uses pliron reports.
                    None => Some(
                        *undefined
                            .entry(u.name.clone())
                            .or_insert_with(|| ForwardRefOp::new(ctx).get_result(ctx)),
                    ),
                    _ => None,
                },
            };
            if let Some(value) = value {
                out.push(Event::OperandUse {
                    value,
                    start: u.start,
                    end,
                });
            }
        }
        out
    }
}

/// Parse `input` as a top-level operation, recording what was parsed where.
/// With `recover`, errors are reported in the recording and the rest of the
/// document is still parsed; the result is an error only if the top-level
/// operation itself does not parse.
pub(crate) fn parse_recorded(
    ctx: &mut Context,
    input: &str,
    opts: RecordOptions,
) -> (Result<Ptr<Operation>>, Recording) {
    let original = Text::new(input);
    let end_pos = |offset: usize| {
        let (line, column) = original.position(offset.min(original.len()));
        SourcePosition { line, column }
    };
    let mut chars = original.chars.clone();
    // The original text with what recovery edited blanked: span ends are
    // trimmed to it.
    let mut visible = original.chars.clone();
    let mut errors: Vec<RecordedError> = Vec::new();
    let mut carried = Carried::default();
    let mut attempts = 0;
    loop {
        attempts += 1;
        // The first parse is of the input as it is.
        let (text, source) = if attempts == 1 {
            (original.clone(), std::borrow::Cow::Borrowed(input))
        } else {
            (
                Text::from_chars(chars.clone()),
                std::borrow::Cow::Owned(chars.iter().collect::<String>()),
            )
        };
        let Attempt {
            result,
            events,
            tokens,
        } = parse_once(ctx, &source);
        let err = match result {
            Ok(top) => {
                let events = finish(
                    ctx,
                    top,
                    events,
                    tokens,
                    &text,
                    original.len(),
                    &visible,
                    opts,
                );
                let mut all = carried.into_events(ctx, &text, &events);
                all.splice(0..0, events);
                return (
                    Ok(top),
                    Recording {
                        events: all,
                        errors,
                    },
                );
            }
            Err(err) => err,
        };
        // The scratch parse's events are only for planning: they belong to
        // another context.
        let (err, scratch_events) = unmask_outline_error(&text, err);
        let plan_events = scratch_events.as_ref().unwrap_or(&events);
        let (pos, message) = describe_error(&err);
        let at = offset(&text, pos);
        if opts.recover && attempts <= MAX_RECOVERIES {
            let failure = match unresolved_name(&err) {
                Some(name) => {
                    let uses = unresolved_uses(&text, plan_events, at, &name);
                    if uses.is_empty() {
                        Failure::Other(at)
                    } else {
                        Failure::Unresolved(uses)
                    }
                }
                None => Failure::Other(at),
            };
            let failed = FailedParse {
                failure,
                message: message.clone(),
                defined_twice: defined_twice(&err),
                ops: plan_events
                    .iter()
                    .filter_map(|e| match e {
                        ParseEvent::Op { span, .. } => {
                            Some((offset(&text, span.start), offset(&text, span.end)))
                        }
                        _ => None,
                    })
                    .collect(),
            };
            if let Some(plan) = recover::plan(&text.chars, &failed)
                && plan.apply(&mut chars)
            {
                let blanked: HashSet<usize> = plan.overwrite.iter().map(|(at, _)| *at).collect();
                for at in &blanked {
                    if let Some(c) = visible.get_mut(*at) {
                        *c = ' ';
                    }
                }
                carried.keep(ctx, events, tokens, &text, original.len(), &blanked);
                for (at, message) in plan.diags {
                    let pos = end_pos(at);
                    if !errors.iter().any(|e| e.pos == pos && e.message == message) {
                        errors.push(RecordedError { pos, message });
                    }
                }
                continue;
            }
        }
        // The placeholders of the last parse are left out.
        let placeholder = PlaceholderOp::get_opid_static();
        let placeholders: HashSet<Ptr<Operation>> = events
            .iter()
            .filter_map(|e| match e {
                ParseEvent::Op { op, .. } if Operation::get_opid(*op, ctx) == placeholder => {
                    Some(*op)
                }
                _ => None,
            })
            .collect();
        let mut events = convert(
            events,
            tokens,
            &text,
            original.len(),
            &placeholders,
            &HashMap::new(),
            Some(&visible),
        );
        events.extend(carried.events);
        let loc = Location::SrcPos {
            src: Source::InMemory,
            pos: end_pos(at),
        };
        return (
            pliron::input_err!(loc, "{}", message),
            Recording { events, errors },
        );
    }
}

/// The operations and blocks of `op`, recursively.
fn walk(
    ctx: &Context,
    op: Ptr<Operation>,
    ops: &mut Vec<Ptr<Operation>>,
    blocks: &mut HashSet<Ptr<BasicBlock>>,
) {
    ops.push(op);
    let regions: Vec<_> = op.deref(ctx).regions().collect();
    for r in regions {
        let bs: Vec<_> = r.deref(ctx).iter(ctx).collect();
        for b in bs {
            blocks.insert(b);
            let children: Vec<_> = b.deref(ctx).iter(ctx).collect();
            for c in children {
                walk(ctx, c, ops, blocks);
            }
        }
    }
}

/// After a successful parse: remove the placeholders, set the parsed
/// locations, and convert the events.
#[allow(clippy::too_many_arguments)]
fn finish(
    ctx: &mut Context,
    top: Ptr<Operation>,
    events: Vec<ParseEvent>,
    tokens: Vec<(&'static str, SourcePosition, SourcePosition)>,
    text: &Text,
    original_len: usize,
    visible: &[char],
    opts: RecordOptions,
) -> Vec<Event> {
    let mut ops = Vec::new();
    let mut blocks = HashSet::new();
    walk(ctx, top, &mut ops, &mut blocks);
    let placeholder = PlaceholderOp::get_opid_static();
    let placeholders: HashSet<Ptr<Operation>> = ops
        .iter()
        .filter(|op| Operation::get_opid(**op, ctx) == placeholder)
        .copied()
        .collect();
    // Their results become undefined values.
    let mut subst = HashMap::new();
    for op in &placeholders {
        let results: Vec<Value> = op.deref(ctx).results().collect();
        for r in results {
            let undefined = ForwardRefOp::new(ctx).get_result(ctx);
            r.replace_all_uses_with(ctx, &undefined);
            subst.insert(r, undefined);
        }
        Operation::erase(*op, ctx);
    }
    if opts.keep_parsed_locations {
        let live: HashSet<Ptr<Operation>> = ops
            .into_iter()
            .filter(|op| !placeholders.contains(op))
            .collect();
        for e in &events {
            match e {
                ParseEvent::Op { op, span, .. } if live.contains(op) => {
                    op.deref_mut(ctx).set_loc(Location::SrcPos {
                        src: Source::InMemory,
                        pos: span.start,
                    });
                }
                ParseEvent::BlockDef { block, name, .. } if blocks.contains(block) => {
                    block.deref_mut(ctx).set_loc(name.1.clone());
                }
                _ => {}
            }
        }
    }
    convert(
        events,
        tokens,
        text,
        original_len,
        &placeholders,
        &subst,
        Some(visible),
    )
}

/// Convert pliron's events to the engine's. Placeholders are left out; the
/// results of those already removed (`subst`) are defined at their names as
/// the undefined values that replaced them. With `trim`, span ends do not
/// include the white space before them in it.
fn convert(
    events: Vec<ParseEvent>,
    tokens: Vec<(&'static str, SourcePosition, SourcePosition)>,
    text: &Text,
    original_len: usize,
    placeholders: &HashSet<Ptr<Operation>>,
    subst: &HashMap<Value, Value>,
    trim: Option<&[char]>,
) -> Vec<Event> {
    // Uses of forward references are uses of what replaced them.
    let mut fwd_values = HashMap::new();
    let mut fwd_blocks = HashMap::new();
    for e in &events {
        match e {
            ParseEvent::ValueDef {
                value,
                replaced: Some(r),
                ..
            } => {
                fwd_values.insert(*r, *value);
            }
            ParseEvent::BlockDef {
                block,
                replaced: Some(r),
                ..
            } => {
                fwd_blocks.insert(*r, *block);
            }
            _ => {}
        }
    }
    let value = |v: Value| {
        let v = fwd_values.get(&v).copied().unwrap_or(v);
        subst.get(&v).copied().unwrap_or(v)
    };
    let position = |offset: usize| {
        let (line, column) = text.position(offset);
        SourcePosition { line, column }
    };
    // Ends past the original text (closing braces recovery appended) end
    // at its end.
    let clamp = |start: SourcePosition, end_pos: SourcePosition| {
        let start = offset(text, start);
        let given = offset(text, end_pos);
        let mut end = given.min(original_len);
        if let Some(visible) = trim {
            while end > start && visible.get(end - 1).is_some_and(|c| c.is_whitespace()) {
                end -= 1;
            }
        }
        if end == given { end_pos } else { position(end) }
    };
    let after = |pos: SourcePosition, len: usize| SourcePosition {
        line: pos.line,
        column: pos.column + len as i32,
    };
    let name_span = |name: &(Identifier, Location), extra: usize| {
        let start = src_pos(&name.1)?;
        Some((start, after(start, name.0.as_ref().chars().count() + extra)))
    };

    let mut out = Vec::with_capacity(events.len() + tokens.len());
    for e in events {
        let ev = match e {
            ParseEvent::Op { op, span, id_span } => {
                if placeholders.contains(&op) {
                    continue;
                }
                Event::Op {
                    op,
                    start: span.start,
                    opid_start: id_span.start,
                    opid_end: id_span.end,
                    end: clamp(span.start, span.end),
                }
            }
            ParseEvent::Type { ty, span, id_span } => Event::Type {
                ty,
                start: span.start,
                id_end: id_span.end,
                end: clamp(span.start, span.end),
            },
            ParseEvent::Attr { span, id_span } => Event::Attr {
                start: span.start,
                id_end: id_span.end,
                end: clamp(span.start, span.end),
            },
            ParseEvent::AttrKey(span) => Event::AttrKey {
                start: span.start,
                end: clamp(span.start, span.end),
            },
            ParseEvent::Literal(span) => Event::Keyword {
                start: span.start,
                end: clamp(span.start, span.end),
            },
            ParseEvent::Region { region, span } => {
                let (s, e) = (offset(text, span.start), offset(text, span.end));
                let open = (s..e)
                    .find(|i| !text.chars[*i].is_whitespace())
                    .unwrap_or(s);
                let close = (s..e).rev().find(|i| !text.chars[*i].is_whitespace());
                Event::Region {
                    region: Some(region),
                    open: position(open),
                    close: close.filter(|c| *c < original_len).map(position),
                }
            }
            ParseEvent::ValueDef { value: v, name, .. } => {
                let of_placeholder = match v.defining_entity() {
                    DefiningEntity::Op(op) => placeholders.contains(&op),
                    DefiningEntity::Block(_) => false,
                };
                if of_placeholder && !subst.contains_key(&v) {
                    continue;
                }
                let Some((start, end)) = name_span(&name, 0) else {
                    continue;
                };
                match (v.defining_entity(), subst.get(&v)) {
                    (_, Some(undefined)) => Event::ResultDef {
                        value: *undefined,
                        start,
                        end,
                    },
                    (DefiningEntity::Block(_), None) => Event::BlockArgDef {
                        value: v,
                        start,
                        end,
                    },
                    (DefiningEntity::Op(_), None) => Event::ResultDef {
                        value: v,
                        start,
                        end,
                    },
                }
            }
            ParseEvent::ValueUse { value: v, name } => {
                let Some((start, end)) = name_span(&name, 0) else {
                    continue;
                };
                Event::OperandUse {
                    value: value(v),
                    start,
                    end,
                }
            }
            ParseEvent::BlockDef { block, name, .. } => {
                let Some((start, end)) = name_span(&name, 1) else {
                    continue;
                };
                Event::BlockLabel { block, start, end }
            }
            ParseEvent::BlockUse { block, name } => {
                let Some((start, end)) = name_span(&name, 1) else {
                    continue;
                };
                Event::SuccessorUse {
                    block: fwd_blocks.get(&block).copied().unwrap_or(block),
                    start,
                    end,
                }
            }
            // Events of newer plirons.
            #[allow(unreachable_patterns)]
            _ => continue,
        };
        out.push(ev);
    }
    out.extend(
        tokens
            .into_iter()
            .map(|(kind, start, end)| Event::Token { kind, start, end }),
    );
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn placeholder_op_name() {
        assert_eq!(
            PlaceholderOp::get_opid_static().to_string(),
            recover::PLACEHOLDER_OP
        );
    }
}
