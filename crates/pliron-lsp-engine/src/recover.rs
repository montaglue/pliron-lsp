//! Error recovery on the text, for plirons that report parse events through
//! `ParseListener` (pliron's parser stops at the first error).
//!
//! After a failed parse, [`plan`] edits the text so that the error goes away,
//! and the engine parses it again: the failed operation statement becomes a
//! placeholder operation with the same result names (so that later uses of
//! them are not errors too), a missing `;` is inserted, a stray one removed,
//! unclosed regions are closed. Every edit keeps the line and column of every
//! other character: it overwrites characters, or appends to the end of the
//! text. Positions from later parses are therefore positions in the
//! original document.
//!
//! The statement around an error is found like the instrumented pliron of
//! older versions found it while parsing: statements are separated by `;`,
//! blocks start with a `^label` header and end at the next header or at the
//! `}` of their region, and after an error the input is skipped to the next
//! `;`, block header, closing `}` or operation at the start of a line.

// Only plirons with `ParseListener` use it, but it is plain text logic and
// is tested in every build.
#![cfg_attr(not(feature = "pliron_listener"), allow(dead_code))]

use std::collections::HashSet;

/// The operation that stands in for a statement that does not parse. The
/// engine registers it and removes it from the parsed IR again.
pub(crate) const PLACEHOLDER_OP: &str = "lsp.x";

pub(crate) const MSG_EXPECTED_SEMI: &str = "expected `;` between operations";
pub(crate) const MSG_OP_AFTER_SEMI: &str =
    "expected an operation after `;` (`;` only separates operations)";
pub(crate) const MSG_UNEXPECTED_AFTER_OP: &str = "unexpected input after operation";
pub(crate) const MSG_UNCLOSED: &str = "unclosed region: expected `}`";
pub(crate) const MSG_EXPECTED_HEADER: &str = "expected a block header (`^label(...):`) or `}`";

/// Text as characters, with line/column (1-based, counted in characters,
/// like `combine`'s source positions) to offset conversion.
#[derive(Clone, Debug)]
pub(crate) struct Text {
    pub chars: Vec<char>,
    line_starts: Vec<usize>,
}

impl Text {
    pub fn new(s: &str) -> Self {
        Self::from_chars(s.chars().collect())
    }

    pub fn from_chars(chars: Vec<char>) -> Self {
        let mut line_starts = vec![0];
        for (i, c) in chars.iter().enumerate() {
            if *c == '\n' {
                line_starts.push(i + 1);
            }
        }
        Text { chars, line_starts }
    }

    pub fn len(&self) -> usize {
        self.chars.len()
    }

    /// The offset of a (1-based) line and column, clamped to the text.
    pub fn offset(&self, line: i32, column: i32) -> usize {
        let line = (line.max(1) as usize).min(self.line_starts.len());
        let start = self.line_starts[line - 1];
        let end = self
            .line_starts
            .get(line)
            .map_or(self.chars.len(), |next| next - 1);
        (start + column.max(1) as usize - 1).min(end.max(start))
    }

    /// The (1-based) line and column of an offset.
    pub fn position(&self, offset: usize) -> (i32, i32) {
        let offset = offset.min(self.chars.len());
        let line = self.line_starts.partition_point(|s| *s <= offset);
        let start = self.line_starts[line - 1];
        (line as i32, (offset - start) as i32 + 1)
    }
}

/// What kind of error a failed parse ended with.
#[derive(Clone, Debug)]
pub(crate) enum Failure {
    /// Uses of names that are not defined, at these offsets: (offset, name
    /// length in characters, is a block label (`^name`), the name). pliron
    /// reports them when it leaves a region, at the region.
    Unresolved(Vec<(usize, usize, bool, String)>),
    /// Any other error, at an offset.
    Other(usize),
}

/// What [`plan`] knows about the failed parse.
#[derive(Clone, Debug)]
pub(crate) struct FailedParse {
    pub failure: Failure,
    /// The error message (for [`Failure::Other`]).
    pub message: String,
    /// The error is a name defined twice.
    pub defined_twice: bool,
    /// (start, end) offsets of the operations that were parsed.
    pub ops: Vec<(usize, usize)>,
}

/// Text edits that make an error go away, and the diagnostics to report
/// for it.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(crate) struct Plan {
    /// (offset, character) to overwrite.
    pub overwrite: Vec<(usize, char)>,
    /// Text to append.
    pub append: String,
    /// (offset, message).
    pub diags: Vec<(usize, String)>,
}

impl Plan {
    /// Apply the edits; returns whether the text changed.
    pub fn apply(&self, chars: &mut Vec<char>) -> bool {
        let before: Vec<(usize, char)> = self
            .overwrite
            .iter()
            .filter_map(|(at, _)| chars.get(*at).map(|c| (*at, *c)))
            .collect();
        for (at, c) in &self.overwrite {
            if let Some(old) = chars.get_mut(*at) {
                *old = *c;
            }
        }
        chars.extend(self.append.chars());
        !self.append.is_empty() || before.iter().any(|(at, c)| chars[*at] != *c)
    }

    /// Blank `[start, end)`, keeping line breaks.
    fn blank(&mut self, c: &[char], start: usize, end: usize) {
        for (i, ch) in c.iter().enumerate().take(end.min(c.len())).skip(start) {
            if *ch != '\n' && *ch != '\r' && *ch != ' ' {
                self.overwrite.push((i, ' '));
            }
        }
    }

    fn put(&mut self, at: usize, s: &str) {
        for (i, ch) in s.chars().enumerate() {
            self.overwrite.push((at + i, ch));
        }
    }
}

/// Where recovery stopped skipping.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Sync {
    /// After a `;` (the returned offset is past it).
    Semicolon,
    /// An operation at the start of a line.
    NewOp,
    /// A block header (`^`) at the start of a line.
    BlockHeader,
    /// A `}` at the start of a line.
    CloseBrace,
    Eof,
}

/// Skip from `from` to a synchronisation point; returns it and its offset.
/// Braces are tracked so that the regions of a broken operation are skipped
/// as a whole; a `}` in the middle of a line that does not match an opened
/// `{` is assumed to close a group opened before the error and is ignored.
pub(crate) fn skip_to_sync(
    c: &[char],
    from: usize,
    mut at_line_start: bool,
    stop_at_new_op: bool,
) -> (Sync, usize) {
    let mut depth = 0u32;
    let mut i = from;
    while i < c.len() {
        let ch = c[i];
        if ch == '\n' {
            at_line_start = true;
            i += 1;
            continue;
        }
        if ch.is_whitespace() {
            i += 1;
            continue;
        }
        if at_line_start && depth == 0 {
            if ch == '}' {
                return (Sync::CloseBrace, i);
            }
            if ch == '^' {
                return (Sync::BlockHeader, i);
            }
            if stop_at_new_op && (ch.is_alphabetic() || ch == '_') {
                return (Sync::NewOp, i);
            }
        }
        at_line_start = false;
        i += 1;
        match ch {
            '"' => i = skip_string(c, i - 1),
            ';' if depth == 0 => return (Sync::Semicolon, i),
            '{' => depth += 1,
            '}' => depth = depth.saturating_sub(1),
            _ => {}
        }
    }
    (Sync::Eof, c.len())
}

/// The offset past the string literal that starts at `at` (a `"`).
fn skip_string(c: &[char], at: usize) -> usize {
    let mut i = at + 1;
    while i < c.len() {
        match c[i] {
            '\\' => i += 2,
            '"' => return i + 1,
            _ => i += 1,
        }
    }
    c.len()
}

/// Does the `{` at `at` open a region (rather than an attribute
/// dictionary, say)? A region starts with a block header or is empty, and
/// pliron prints it with a line break after the `{`. Braces right after
/// `<` (`<{...}>`) or `!` (pliron-llvm's metadata `!{...}`) are not regions.
fn opens_region(c: &[char], at: usize) -> bool {
    if at > 0 && matches!(c[at - 1], '<' | '!') {
        return false;
    }
    let mut i = at + 1;
    while i < c.len() && (c[i] == ' ' || c[i] == '\t' || c[i] == '\r') {
        i += 1;
    }
    if i >= c.len() || c[i] == '\n' {
        return true;
    }
    while i < c.len() && c[i].is_whitespace() {
        i += 1;
    }
    i >= c.len() || c[i] == '^' || c[i] == '}'
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Frame {
    /// In a region, between blocks.
    Region,
    /// In the header of the block whose `^` is at `start`.
    Header { start: usize },
    /// In a block: the statement being read started at `stmt`.
    Block { stmt: Option<usize> },
    /// In brackets that are not a region.
    Group(char),
}

/// Where an offset is in the IR structure.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Locus {
    /// Outside every region: the top-level operation itself, or after it.
    TopLevel,
    /// In a region but outside its blocks.
    RegionLevel,
    /// In the header of the block whose `^` is at `start`.
    Header { start: usize },
    /// In the operation statement that starts at `start`.
    Statement { start: usize },
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Scan {
    pub locus: Locus,
    /// Regions open at the offset.
    pub open_regions: usize,
}

/// Where `at` is in the IR structure of `c`.
pub(crate) fn locate(c: &[char], at: usize) -> Scan {
    let mut stack: Vec<Frame> = Vec::new();
    let mut i = 0;
    let mut line_start = true;
    let end = at.min(c.len());
    while i < end {
        let ch = c[i];
        if ch == '\n' {
            line_start = true;
            i += 1;
            continue;
        }
        if ch.is_whitespace() {
            i += 1;
            continue;
        }
        let at_line_start = line_start;
        line_start = false;
        match stack.last_mut() {
            Some(Frame::Block { stmt }) => {
                if ch == ';' {
                    *stmt = None;
                    i += 1;
                    continue;
                }
                if at_line_start && ch == '^' {
                    stack.pop();
                    stack.push(Frame::Header { start: i });
                    i += 1;
                    continue;
                }
                if ch == '}' {
                    stack.pop();
                    if stack.last() == Some(&Frame::Region) {
                        stack.pop();
                    }
                    i += 1;
                    continue;
                }
                if stmt.is_none() {
                    *stmt = Some(i);
                }
            }
            Some(Frame::Region) => {
                match ch {
                    '^' => stack.push(Frame::Header { start: i }),
                    '}' => {
                        stack.pop();
                    }
                    '"' => {
                        i = skip_string(c, i);
                        continue;
                    }
                    _ => {}
                }
                i += 1;
                continue;
            }
            Some(Frame::Header { .. }) if ch == ':' => {
                stack.pop();
                stack.push(Frame::Block { stmt: None });
                i += 1;
                continue;
            }
            _ => {}
        }
        match ch {
            '"' => {
                i = skip_string(c, i);
                continue;
            }
            '(' | '[' => stack.push(Frame::Group(ch)),
            '{' if opens_region(c, i) => stack.push(Frame::Region),
            '{' => stack.push(Frame::Group('{')),
            ')' | ']' | '}' => {
                let open = match ch {
                    ')' => '(',
                    ']' => '[',
                    _ => '{',
                };
                if stack.last() == Some(&Frame::Group(open)) {
                    stack.pop();
                }
            }
            _ => {}
        }
        i += 1;
    }
    let open_regions = stack.iter().filter(|f| **f == Frame::Region).count();
    let innermost = stack.iter().rev().find(|f| !matches!(f, Frame::Group(_)));
    // At the `^` of a block header (errors in the header are reported there).
    if c.get(end) == Some(&'^') {
        match innermost {
            Some(Frame::Region) => {
                return Scan {
                    locus: Locus::Header { start: end },
                    open_regions,
                };
            }
            Some(Frame::Block { .. }) if line_start || at_line_start(c, end) => {
                return Scan {
                    locus: Locus::Header { start: end },
                    open_regions,
                };
            }
            _ => {}
        }
    }
    let locus = match innermost {
        None => Locus::TopLevel,
        Some(Frame::Region) => Locus::RegionLevel,
        Some(Frame::Header { start }) => Locus::Header { start: *start },
        Some(Frame::Block { stmt }) => Locus::Statement {
            start: stmt.unwrap_or_else(|| next_non_space(c, end)),
        },
        Some(Frame::Group(_)) => unreachable!(),
    };
    Scan {
        locus,
        open_regions,
    }
}

fn next_non_space(c: &[char], from: usize) -> usize {
    (from..c.len())
        .find(|i| !c[*i].is_whitespace())
        .unwrap_or(c.len())
}

fn prev_non_space(c: &[char], before: usize) -> Option<usize> {
    (0..before.min(c.len()))
        .rev()
        .find(|i| !c[*i].is_whitespace())
}

fn is_ident_start(c: char) -> bool {
    c.is_ascii_alphabetic() || c == '_'
}

fn is_ident(c: char) -> bool {
    c.is_ascii_alphanumeric() || c == '_'
}

/// Where the operation name of the statement at `start` begins: after its
/// result names (`a, b = `), if it has any.
pub(crate) fn op_name_start(c: &[char], start: usize) -> usize {
    let mut i = start;
    loop {
        if !c.get(i).copied().is_some_and(is_ident_start) {
            return start;
        }
        while c.get(i).copied().is_some_and(is_ident) {
            i += 1;
        }
        while c.get(i).is_some_and(|ch| ch.is_whitespace()) {
            i += 1;
        }
        match c.get(i) {
            Some(',') => {
                i += 1;
                while c.get(i).is_some_and(|ch| ch.is_whitespace()) {
                    i += 1;
                }
            }
            Some('=') if c.get(i + 1) != Some(&'=') => return next_non_space(c, i + 1),
            _ => return start,
        }
    }
}

/// Is there only white space and outline markers (`!N`, which are parsed
/// after the operation's span ends) from `end` to `at`?
fn ends_before(c: &[char], end: usize, at: usize) -> bool {
    if end > at || end == 0 {
        return false;
    }
    let mut i = end;
    while i < at {
        if c[i].is_whitespace() {
            i += 1;
        } else if c[i] == '!' && c.get(i + 1).is_some_and(|d| d.is_ascii_digit()) {
            i += 1;
            while i < at && c[i].is_ascii_digit() {
                i += 1;
            }
        } else {
            return false;
        }
    }
    true
}

/// Is only white space before `at` on its line?
fn at_line_start(c: &[char], at: usize) -> bool {
    (0..at.min(c.len()))
        .rev()
        .take_while(|i| c[*i] != '\n')
        .all(|i| c[i].is_whitespace())
}

/// The end of the statement at `start` whose error is at `error`: the next
/// synchronisation point (before its `;`), and whether the next operation
/// follows without a `;`.
fn statement_end(c: &[char], start: usize, error: usize) -> (usize, bool) {
    match skip_to_sync(c, error.max(start), false, true) {
        (Sync::Semicolon, i) => (i - 1, false),
        (Sync::NewOp, i) => (i, true),
        (_, i) => (i, false),
    }
}

/// How [`replace_statement`] replaces a statement.
#[derive(Clone, Copy, Default)]
struct Replace {
    /// Keep the result names (on the placeholder).
    keep_results: bool,
    /// The next operation follows without a `;`: insert one.
    needs_semi: bool,
    /// Remove the statement's `;` if nothing follows it in its block (it
    /// would be an error of its own).
    absorb_last_semi: bool,
}

/// Replace the statement at `start` (which ends at `end`) with a
/// placeholder operation, with the same result names if `keep_results`.
fn replace_statement(plan: &mut Plan, c: &[char], start: usize, end: usize, how: Replace) {
    let name = if how.keep_results {
        op_name_start(c, start)
    } else {
        start
    };
    if how.absorb_last_semi
        && c.get(end) == Some(&';')
        && matches!(
            c.get(next_non_space(c, end + 1)),
            None | Some('}') | Some('^')
        )
    {
        plan.blank(c, end, end + 1);
    }
    let first_line = (name..end).take_while(|i| c[*i] != '\n').count();
    let len = PLACEHOLDER_OP.chars().count();
    if name < end && first_line >= len {
        plan.blank(c, name, end);
        plan.put(name, PLACEHOLDER_OP);
        if how.needs_semi {
            if first_line > len {
                plan.put(name + len, ";");
            } else if let Some(i) = (name + len..end).find(|i| c[*i] == ' ' || c[*i] == '\t') {
                plan.put(i, ";");
            }
        }
        return;
    }
    // No room for the placeholder: remove the statement with a `;` next to
    // it (its results, if any, are lost).
    plan.blank(c, start, end);
    if c.get(end) == Some(&';') {
        plan.blank(c, end, end + 1);
    } else if let Some(p) = prev_non_space(c, start)
        && c[p] == ';'
    {
        plan.blank(c, p, p + 1);
    }
}

/// Where the `outlined_attributes:` section starts (the end of the text if
/// there is none).
pub(crate) fn outlined_section(c: &[char]) -> usize {
    let mut line = 0;
    while line < c.len() {
        let first = (line..c.len())
            .find(|i| !c[*i].is_whitespace() || c[*i] == '\n')
            .unwrap_or(c.len());
        if c[first..].starts_with(&"outlined_attributes:".chars().collect::<Vec<_>>()) {
            return line;
        }
        line = match (line..c.len()).find(|i| c[*i] == '\n') {
            Some(nl) => nl + 1,
            None => c.len(),
        };
    }
    c.len()
}

/// The `!N =` entries of the `outlined_attributes:` section: (N, start of
/// its first line, end of its last line).
fn outline_entries(c: &[char], section: usize) -> Vec<(String, usize, usize)> {
    let mut entries: Vec<(String, usize, usize)> = Vec::new();
    let mut line = section;
    while line < c.len() {
        let next = (line..c.len())
            .find(|i| c[*i] == '\n')
            .map_or(c.len(), |nl| nl + 1);
        let first = (line..next)
            .find(|i| !c[*i].is_whitespace())
            .unwrap_or(next);
        if first < next && c[first] == '!' {
            let digits: String = c[first + 1..next]
                .iter()
                .take_while(|d| d.is_ascii_digit())
                .collect();
            entries.push((digits, line, next));
        } else if let Some(last) = entries.last_mut() {
            // An entry runs to the next one.
            last.2 = next;
        }
        line = next;
    }
    entries
}

/// Outline markers (`!N`) that the plan blanks lose their entries in the
/// `outlined_attributes:` section too: pliron rejects entries for indices
/// that nothing has. (A statement replaced by a placeholder loses its
/// marker: its outlined attributes and location are not needed.)
fn drop_outline_entries(plan: &mut Plan, c: &[char]) {
    let section = outlined_section(c);
    let entries = outline_entries(c, section);
    let mut after = c[..section].to_vec();
    plan.apply(&mut after);
    let mut dropped = HashSet::new();
    let mut i = 0;
    while i < section {
        if c[i] == '!' && c.get(i + 1).is_some_and(|d| d.is_ascii_digit()) {
            let mut j = i + 1;
            while j < section && c[j].is_ascii_digit() {
                j += 1;
            }
            if after[i] != '!' {
                dropped.insert(c[i + 1..j].iter().collect::<String>());
            }
            i = j;
        } else {
            i += 1;
        }
    }
    for (n, start, end) in entries {
        if dropped.contains(&n) {
            plan.blank(c, start, end);
        }
    }
}

/// The end of the block whose header starts at `start`: the next block
/// header or the `}` of its region.
fn block_end(c: &[char], start: usize) -> usize {
    let mut i = start;
    loop {
        match skip_to_sync(c, i, false, false) {
            (Sync::Semicolon, next) => i = next,
            (_, end) => return end,
        }
    }
}

/// Text edits that make the error of a failed parse go away. `None` when
/// the error cannot be recovered from (it is in the top-level operation).
pub(crate) fn plan(c: &[char], failed: &FailedParse) -> Option<Plan> {
    let mut plan = plan_edits(c, failed)?;
    drop_outline_entries(&mut plan, c);
    Some(plan)
}

fn plan_edits(c: &[char], failed: &FailedParse) -> Option<Plan> {
    let mut plan = Plan::default();
    let at = match &failed.failure {
        Failure::Unresolved(uses) => {
            // Each statement with an undefined name becomes a placeholder
            // (the outermost of nested ones).
            let mut stmts: Vec<(usize, usize)> = Vec::new();
            for (offset, _, is_label, name) in uses {
                let message = if *is_label {
                    format!("Block label ^{name} is not defined in this region")
                } else {
                    format!("Value {name} is not defined in this scope")
                };
                plan.diags.push((*offset, message));
                if let Locus::Statement { start } = locate(c, *offset).locus {
                    let (end, _) = statement_end(c, start, start);
                    stmts.push((start, end));
                }
            }
            stmts.sort();
            stmts.dedup();
            let outer: Vec<(usize, usize)> = stmts
                .iter()
                .filter(|(s, e)| {
                    !stmts
                        .iter()
                        .any(|(os, oe)| (os, oe) != (s, e) && os <= s && e <= oe)
                })
                .copied()
                .collect();
            if outer.is_empty() {
                return None;
            }
            for (start, end) in outer {
                let how = Replace {
                    keep_results: true,
                    ..Replace::default()
                };
                replace_statement(&mut plan, c, start, end, how);
            }
            return Some(plan);
        }
        Failure::Other(at) => (*at).min(c.len()),
    };
    let scan = locate(c, at);
    if scan.locus == Locus::TopLevel {
        return None;
    }
    let message = failed.message.clone();
    let next = c.get(at).copied();
    let prev = prev_non_space(c, at);

    // A `;` before the end of a block.
    if matches!(next, None | Some('}') | Some('^'))
        && let Some(p) = prev
        && c[p] == ';'
        && matches!(locate(c, p).locus, Locus::Statement { .. })
    {
        plan.blank(c, p, p + 1);
        plan.diags.push((at, MSG_OP_AFTER_SEMI.into()));
        return Some(plan);
    }

    // Right after an operation that parsed.
    if let (Some(n), Some(p)) = (next, prev)
        && !matches!(n, '}' | '^' | ';')
        && failed.ops.iter().any(|(_, e)| ends_before(c, *e, at))
    {
        if at_line_start(c, at) {
            let space = (p + 1..at).rev().find(|i| c[*i] == ' ' || c[*i] == '\t');
            if let Some(i) = space {
                plan.put(i, ";");
                plan.diags.push((at, MSG_EXPECTED_SEMI.into()));
                return Some(plan);
            }
        } else {
            let (end, needs_semi) = statement_end(c, at, at);
            let last = c.get(end) == Some(&';')
                && matches!(
                    c.get(next_non_space(c, end + 1)),
                    None | Some('}') | Some('^')
                );
            plan.blank(c, at, if last { end + 1 } else { end });
            if needs_semi {
                plan.put(at, ";");
            }
            plan.diags.push((at, MSG_UNEXPECTED_AFTER_OP.into()));
            return Some(plan);
        }
    }

    if at >= c.len() || c[at..].iter().all(|ch| ch.is_whitespace()) {
        match scan.locus {
            // An operation cut off by the end of the text.
            Locus::Statement { start }
                if start < c.len() && !failed.ops.iter().any(|(s, _)| *s == start) =>
            {
                let how = Replace {
                    keep_results: true,
                    ..Replace::default()
                };
                replace_statement(&mut plan, c, start, c.len(), how);
                plan.diags.push((at, message));
            }
            // A block header cut off.
            Locus::Header { start } => {
                plan.blank(c, start, c.len());
                plan.diags.push((at, message));
            }
            _ => {}
        }
        plan.append = format!("\n{}", "}".repeat(scan.open_regions));
        plan.diags.push((at, MSG_UNCLOSED.into()));
        return Some(plan);
    }

    match scan.locus {
        Locus::TopLevel => unreachable!(),
        Locus::Statement { start } => {
            let (end, needs_semi) = statement_end(c, start, at);
            let how = Replace {
                // A result name defined twice goes away with the statement.
                keep_results: !failed.defined_twice,
                needs_semi,
                absorb_last_semi: true,
            };
            replace_statement(&mut plan, c, start, end, how);
            plan.diags.push((at, message));
        }
        Locus::Header { start } => {
            plan.blank(c, start, block_end(c, start));
            plan.diags.push((at, message));
        }
        Locus::RegionLevel => {
            let (_, end) = skip_to_sync(c, at, false, false);
            plan.blank(c, at, end);
            plan.diags.push((at, MSG_EXPECTED_HEADER.into()));
        }
    }
    Some(plan)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Apply the plan for an error at the first `@@` of `text` (removed).
    fn fix(text: &str, message: &str, ops: &[(&str, &str)]) -> (String, Vec<(usize, String)>) {
        let at = text.find("@@").expect("no @@ in text");
        let text = text.replacen("@@", "", 1);
        let c: Vec<char> = text.chars().collect();
        let ops = ops
            .iter()
            .map(|(start, end)| {
                let s = text.find(start).unwrap();
                (s, text.find(end).unwrap() + end.len())
            })
            .collect();
        let failed = FailedParse {
            defined_twice: message.contains("defined more than once"),
            failure: Failure::Other(at),
            message: message.into(),
            ops,
        };
        let plan = plan(&c, &failed).expect("no plan");
        let mut c2 = c.clone();
        assert!(plan.apply(&mut c2), "plan does not change the text");
        let fixed: String = c2.iter().collect();
        // Every original character keeps its line and column.
        let lines = |s: &str| s.split('\n').map(|l| l.chars().count()).collect::<Vec<_>>();
        let (old, new) = (
            lines(&text),
            lines(&fixed[..fixed.len() - plan.append.len()]),
        );
        assert_eq!(old, new, "{fixed:?}");
        (fixed, plan.diags)
    }

    const MODULE: &str = "builtin.module @m {\n  ^entry():\n";

    #[test]
    fn positions() {
        let t = Text::new("ab\ncd\n");
        assert_eq!(t.offset(2, 2), 4);
        assert_eq!(t.position(4), (2, 2));
        assert_eq!(t.position(6), (3, 1));
        assert_eq!(t.offset(9, 9), 6);
    }

    #[test]
    fn statements_and_regions() {
        let text = "builtin.module @m {\n  ^entry():\n  x = a.b <{k = 1}>;\n  f.g {\n    ^bb0(y: t.i):\n    z = c.d y\n  }\n}\n";
        let c: Vec<char> = text.chars().collect();
        let at = |s: &str| text.find(s).unwrap();
        assert_eq!(locate(&c, 3).locus, Locus::TopLevel);
        assert_eq!(
            locate(&c, at("1}")).locus,
            Locus::Statement { start: at("x =") }
        );
        assert_eq!(
            locate(&c, at("t.i")).locus,
            Locus::Header { start: at("^bb0") }
        );
        let inner = locate(&c, at("c.d"));
        assert_eq!(inner.locus, Locus::Statement { start: at("z =") });
        assert_eq!(inner.open_regions, 2);
        assert_eq!(locate(&c, c.len()).open_regions, 0);
        assert_eq!(op_name_start(&c, at("x =")), at("a.b"));
        assert_eq!(op_name_start(&c, at("f.g")), at("f.g"));
    }

    #[test]
    fn metadata_braces_are_not_regions() {
        let text = format!("{MODULE}  x = m.node !{{\n    1, 2 }};\n  t.a\n}}\n");
        let c: Vec<char> = text.chars().collect();
        let at = text.find("2 }").unwrap();
        assert_eq!(
            locate(&c, at).locus,
            Locus::Statement {
                start: text.find("x =").unwrap()
            }
        );
    }

    #[test]
    fn failed_op_becomes_a_placeholder() {
        let (t, d) = fix(
            &format!("{MODULE}  x = @@llvm.ad a, b;\n  llvm.return x\n}}\n"),
            "Unregistered Op llvm.ad",
            &[],
        );
        assert_eq!(
            t,
            format!("{MODULE}  x = lsp.x       ;\n  llvm.return x\n}}\n")
        );
        assert_eq!(d[0].1, "Unregistered Op llvm.ad");
        // The error is inside the op; its region is skipped as a whole.
        let (t, _) = fix(
            &format!("{MODULE}  f.g @@bad {{\n    ^b():\n    a.b; c.d\n  }};\n  h.i\n}}\n"),
            "e",
            &[],
        );
        assert_eq!(
            t,
            format!("{MODULE}  lsp.x    \n         \n            \n   ;\n  h.i\n}}\n")
        );
    }

    #[test]
    fn next_op_without_semicolon() {
        // The failed op is followed by an op on the next line, without `;`.
        let (t, _) = fix(&format!("{MODULE}  @@t.bad 1\n  t.ok\n}}\n"), "e", &[]);
        assert_eq!(t, format!("{MODULE}  lsp.x; \n  t.ok\n}}\n"));
    }

    #[test]
    fn missing_and_stray_semicolons() {
        let (t, d) = fix(
            &format!("{MODULE}  x = t.a 1\n  @@t.b x\n}}\n"),
            "e",
            &[("x = t.a", "t.a 1")],
        );
        assert_eq!(t, format!("{MODULE}  x = t.a 1\n ;t.b x\n}}\n"));
        assert_eq!(d[0].1, MSG_EXPECTED_SEMI);

        let (t, d) = fix(&format!("{MODULE}  t.a 1;\n@@}}\n"), "e", &[]);
        assert_eq!(t, format!("{MODULE}  t.a 1 \n}}\n"));
        assert_eq!(d[0].1, MSG_OP_AFTER_SEMI);

        let (t, d) = fix(
            &format!("{MODULE}  t.a 1 @@junk here; t.b\n}}\n"),
            "e",
            &[("t.a", "t.a 1")],
        );
        assert_eq!(t, format!("{MODULE}  t.a 1          ; t.b\n}}\n"));
        assert_eq!(d[0].1, MSG_UNEXPECTED_AFTER_OP);
        // The block's last `;` goes with the junk.
        let (t, _) = fix(
            &format!("{MODULE}  t.a 1 @@junk;\n}}\n"),
            "e",
            &[("t.a", "t.a 1")],
        );
        assert_eq!(t, format!("{MODULE}  t.a 1      \n}}\n"));
    }

    #[test]
    fn unclosed_regions_are_closed() {
        let (t, d) = fix(
            &format!("{MODULE}  f.g {{\n    ^b():\n    t.ret@@"),
            "Unexpected end of input",
            &[("t.ret", "t.ret")],
        );
        assert_eq!(t, format!("{MODULE}  f.g {{\n    ^b():\n    t.ret\n}}}}"));
        assert_eq!(d, [(t.find("t.ret").unwrap() + 5, MSG_UNCLOSED.into())]);
        // An op cut off by the end of the text.
        let (t, d) = fix(&format!("{MODULE}  x = t.a <@@"), "Unexpected end", &[]);
        assert_eq!(t, format!("{MODULE}  x = lsp.x\n}}"));
        assert_eq!(d.len(), 2);
    }

    #[test]
    fn errors_in_result_names_drop_them() {
        // `x` defined twice: the second statement loses its result names.
        let (t, _) = fix(
            &format!("{MODULE}  x = t.a 1;\n  @@x = t.b 2;\n  t.c x\n}}\n"),
            "Identifier x defined more than once in the scope",
            &[],
        );
        assert_eq!(
            t,
            format!("{MODULE}  x = t.a 1;\n  lsp.x    ;\n  t.c x\n}}\n")
        );
    }

    #[test]
    fn last_semicolon_goes_with_the_failed_op() {
        let (t, d) = fix(&format!("{MODULE}  t.a;\n  @@t.bad 1;\n}}\n"), "e", &[]);
        assert_eq!(t, format!("{MODULE}  t.a;\n  lsp.x   \n}}\n"));
        assert_eq!(d.len(), 1);
    }

    #[test]
    fn text_ends_in_a_block_header() {
        let (t, d) = fix(
            &format!("{MODULE}  t.a;\n  ^bl@@"),
            "Unexpected end of input",
            &[],
        );
        assert_eq!(t, format!("{MODULE}  t.a;\n     \n}}"));
        assert_eq!(d[0].1, "Unexpected end of input");
        assert_eq!(d[1].1, MSG_UNCLOSED);
    }

    #[test]
    fn unchanged_text_is_no_progress() {
        let c: Vec<char> = "  x = lsp.x;\n".chars().collect();
        let mut plan = Plan::default();
        plan.blank(&c, 6, 11);
        plan.put(6, PLACEHOLDER_OP);
        assert!(!plan.apply(&mut c.clone()));
    }

    #[test]
    fn missing_semicolon_after_an_outline_marker() {
        let (t, d) = fix(
            &format!(
                "{MODULE}  x = t.a 1 !6
  @@t.b x !7
}}
"
            ),
            "e",
            &[("x = t.a", "t.a 1")],
        );
        assert_eq!(
            t,
            format!(
                "{MODULE}  x = t.a 1 !6
 ;t.b x !7
}}
"
            )
        );
        assert_eq!(d[0].1, MSG_EXPECTED_SEMI);
    }

    #[test]
    fn outline_markers_and_entries() {
        let section =
            "\noutlined_attributes:\n!1 = [a = b]\n!2 = [c = d,\n  e = f]\n!3 = [g = h]\n";
        // A placeholder or a dropped block loses its markers and their
        // entries.
        let (t, _) = fix(
            &format!("{MODULE}  x = @@t.bad 1 !1;\n  t.ok !3\n}}{section}"),
            "e",
            &[],
        );
        assert!(t.contains("x = lsp.x     ;"), "{t}");
        assert!(!t.contains("!1") && t.contains("!3 = [g = h]"), "{t}");
        let (t, _) = fix(
            &format!("{MODULE}  f.g {{\n  ^b(x: @@bad) !2:\n    t.a !3\n  }}\n}}{section}"),
            "e",
            &[],
        );
        assert!(
            t.contains("!1 = [a = b]") && !t.contains("!2") && !t.contains("!3"),
            "{t}"
        );
        // Entries over several lines go as a whole.
        assert!(!t.contains("e = f"), "{t}");
    }

    #[test]
    fn short_statement_is_removed() {
        let (t, _) = fix(&format!("{MODULE}  @@a.b;\n  t.c\n}}\n"), "e", &[]);
        assert_eq!(t, format!("{MODULE}      \n  t.c\n}}\n"));
        let (t, _) = fix(&format!("{MODULE}  t.c;\n  @@a.b\n}}\n"), "e", &[]);
        assert_eq!(t, format!("{MODULE}  t.c \n     \n}}\n"));
    }

    #[test]
    fn broken_block_header() {
        let (t, _) = fix(
            &format!("{MODULE}  f.g {{\n  ^b(x: @@bad):\n    t.a x\n  ^c():\n    t.b\n  }}\n}}\n"),
            "e",
            &[],
        );
        assert_eq!(
            t,
            format!("{MODULE}  f.g {{\n             \n         \n  ^c():\n    t.b\n  }}\n}}\n")
        );
    }

    #[test]
    fn errors_at_a_block_header() {
        // A label defined twice is reported at its `^`: the error is in that
        // header, not in the statement before it (which has no `;`).
        let (t, _) = fix(
            &format!("{MODULE}  f.g {{\n  ^b():\n    t.r x\n  @@^b():\n    t.s\n  }}\n}}\n"),
            "Identifier b defined more than once in the scope",
            &[],
        );
        assert_eq!(
            t,
            format!("{MODULE}  f.g {{\n  ^b():\n    t.r x\n       \n       \n  }}\n}}\n")
        );
    }

    #[test]
    fn ops_outside_blocks() {
        let (t, d) = fix(
            &format!("{MODULE}  f.g {{\n    @@t.a\n  }}\n}}\n"),
            "e",
            &[],
        );
        assert_eq!(t, format!("{MODULE}  f.g {{\n       \n  }}\n}}\n"));
        assert_eq!(d[0].1, MSG_EXPECTED_HEADER);
    }

    #[test]
    fn undefined_names() {
        let text =
            format!("{MODULE}  z = t.add x, w;\n  t.f {{\n    ^b():\n    t.br ^nope\n  }}\n}}\n");
        let c: Vec<char> = text.chars().collect();
        let w = text.find("w;").unwrap();
        let nope = text.find("^nope").unwrap();
        let failed = FailedParse {
            failure: Failure::Unresolved(vec![
                (w, 1, false, "w".into()),
                (nope, 5, true, "nope".into()),
            ]),
            message: String::new(),
            defined_twice: false,
            ops: Vec::new(),
        };
        let plan = plan(&c, &failed).unwrap();
        let mut c2 = c.clone();
        plan.apply(&mut c2);
        let t: String = c2.iter().collect();
        assert_eq!(
            t,
            format!("{MODULE}  z = lsp.x     ;\n  t.f {{\n    ^b():\n    lsp.x     \n  }}\n}}\n")
        );
        assert_eq!(
            plan.diags,
            [
                (w, "Value w is not defined in this scope".into()),
                (
                    nope,
                    "Block label ^nope is not defined in this region".into()
                )
            ]
        );
    }

    #[test]
    fn top_level_errors_are_not_recovered() {
        let c: Vec<char> = "builtin.modle @m {\n}\n".chars().collect();
        let failed = FailedParse {
            failure: Failure::Other(0),
            message: "e".into(),
            defined_twice: false,
            ops: Vec::new(),
        };
        assert_eq!(plan(&c, &failed), None);
    }
}
