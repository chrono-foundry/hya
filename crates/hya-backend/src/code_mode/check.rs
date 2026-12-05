use std::cell::Cell;
use std::collections::HashSet;

use hya_native_v3_wire::domain::ToolSchema;
use oxc_allocator::Allocator;
use oxc_ast::{AstKind, ast::*};
use oxc_ast_visit::{Visit, walk};
use oxc_parser::{ParseOptions, Parser};
use oxc_semantic::SemanticBuilder;
use oxc_span::{GetSpan, SourceType, Span};
use oxc_syntax::{
    operator::UnaryOperator,
    scope::{ScopeFlags, ScopeId},
};
use serde_json::Value;

use crate::tool::declaration::identifier as tool_identifier;

use crate::code_mode::{agent, judge};

const SCRIPT_PREFIX: &str = "(async function() {";
const SCRIPT_SUFFIX: &str = "\n})()";
const UNAVAILABLE: &[&str] = &[
    "require",
    "import",
    "process",
    "Bun",
    "fetch",
    "setTimeout",
    "setInterval",
    "setImmediate",
    "Buffer",
    "module",
    "exports",
    "__dirname",
    "__filename",
];

pub(crate) fn wrap_script(script: &str) -> String {
    format!("{SCRIPT_PREFIX}{script}{SCRIPT_SUFFIX}")
}

#[derive(Debug, PartialEq, Eq)]
pub(crate) struct Diagnostic {
    pub(crate) line: usize,
    pub(crate) column: Option<usize>,
    pub(crate) message: String,
}

struct Source<'a> {
    line_starts: Vec<usize>,
    script: &'a str,
}

impl<'a> Source<'a> {
    fn new(script: &'a str) -> Self {
        let mut line_starts = vec![0];
        let mut chars = script.char_indices().peekable();
        while let Some((offset, ch)) = chars.next() {
            let start = match ch {
                '\r' if chars.peek().is_some_and(|(_, ch)| *ch == '\n') => continue,
                '\r' | '\n' | '\u{2028}' | '\u{2029}' => offset + ch.len_utf8(),
                _ => continue,
            };
            line_starts.push(start);
        }
        Self {
            line_starts,
            script,
        }
    }

    fn at(&self, offset: Option<usize>, message: String) -> Diagnostic {
        let Some(offset) = offset else {
            return Diagnostic {
                line: 1,
                column: None,
                message,
            };
        };
        let offset = offset.saturating_sub(SCRIPT_PREFIX.len());
        let line = self.line_starts.partition_point(|start| *start <= offset);
        Diagnostic {
            line,
            column: Some(offset - self.line_starts[line - 1]),
            message,
        }
    }

    fn line(&self, number: usize) -> &str {
        let Some(&start) = self.line_starts.get(number - 1) else {
            return "";
        };
        let end = self
            .line_starts
            .get(number)
            .copied()
            .unwrap_or(self.script.len());
        self.script[start..end].trim_end_matches(['\n', '\r', '\u{2028}', '\u{2029}'])
    }
}

/// A script that passed the check: the tools it may call and its JavaScript,
/// the TypeScript source with type-only syntax blanked in place.
pub(crate) struct Checked {
    pub(crate) schemas: Vec<ToolSchema>,
    pub(crate) javascript: String,
}

pub(crate) fn check(
    script: &str,
    load_schemas: impl FnOnce() -> Vec<ToolSchema>,
    agent_run: bool,
) -> Result<Checked, Vec<Diagnostic>> {
    let wrapped = wrap_script(script);
    let source = Source::new(script);
    let allocator = Allocator::default();
    let parser = Parser::new(&allocator, &wrapped, SourceType::ts().with_script(true))
        .with_options(ParseOptions {
            parse_regular_expression: true,
            ..ParseOptions::default()
        })
        .parse();
    let program = parser.program;
    let mut errors = parser.errors;
    if errors.is_empty() {
        errors = SemanticBuilder::new()
            .with_check_syntax_error(true)
            .build(&program)
            .errors;
    }
    if !errors.is_empty() {
        let mut diagnostics = errors
            .into_iter()
            .map(|error| {
                let offset = error
                    .labels
                    .as_ref()
                    .and_then(|labels| labels.first())
                    .map(|label| label.offset());
                source.at(offset, error.to_string())
            })
            .collect::<Vec<_>>();
        // The TypeScript checks can report one error once per enclosing scope.
        diagnostics.dedup();
        return Err(diagnostics);
    }

    // The entire source must be inside the async function body.
    let valid_wrapper = matches!(program.body.as_slice(), [Statement::ExpressionStatement(stmt)]
        if matches!(&stmt.expression, Expression::CallExpression(call)
            if call.arguments.is_empty() && matches!(call.callee.without_parentheses(),
                Expression::FunctionExpression(func)
                    if func.body.as_ref().is_some_and(|body| body.span.end as usize == wrapped.len() - 3))));
    if !valid_wrapper || !program.directives.is_empty() {
        return Err(vec![
            source.at(None, "Expected an async function body".into()),
        ]);
    }
    let erased = crate::code_mode::erase::erase(&program, &wrapped).map_err(|refused| {
        refused
            .into_iter()
            .map(|(offset, message)| source.at(Some(offset as usize), message))
            .collect::<Vec<_>>()
    })?;
    let schemas = load_schemas();
    let tools = schemas
        .iter()
        .map(|schema| (tool_identifier(schema.name.as_str()), &schema.input_schema))
        .collect();
    let mut visitor = Checker {
        source,
        tools,
        index: crate::code_mode::search::Index::new(&schemas),
        agent_run,
        scopes: Vec::new(),
        stack: Vec::new(),
        next_scope: 0,
        collect: true,
        found: Vec::new(),
    };
    visitor.visit_program(&program);
    visitor.collect = false;
    visitor.next_scope = 0;
    visitor.visit_program(&program);
    if visitor.found.is_empty() {
        let javascript = erased[SCRIPT_PREFIX.len()..erased.len() - SCRIPT_SUFFIX.len()].to_owned();
        Ok(Checked {
            schemas,
            javascript,
        })
    } else {
        visitor
            .found
            .sort_by_key(|diagnostic| (diagnostic.line, diagnostic.column));
        Err(visitor.found)
    }
}

pub(crate) fn render(script: &str, diagnostics: &[Diagnostic]) -> String {
    let source = Source::new(script);
    let mut rendered = String::from(
        "the script was checked before running and made no call; fix it and send it again:",
    );
    use std::fmt::Write as _;
    for item in diagnostics.iter().take(5) {
        let line = source.line(item.line);
        if let Some(column) = item.column {
            let _ = write!(
                rendered,
                "\nL{}:{}: {}\n  {line}\n  {}^",
                item.line,
                column + 1,
                item.message,
                " ".repeat(column)
            );
        } else {
            let _ = write!(rendered, "\nL{}: {}\n  {line}", item.line, item.message);
        }
    }
    if diagnostics.len() > 5 {
        let _ = write!(rendered, "\n… {} more", diagnostics.len() - 5);
    }
    rendered
}

struct Checker<'a> {
    source: Source<'a>,
    tools: Vec<(String, &'a Value)>,
    index: crate::code_mode::search::Index,
    agent_run: bool,
    scopes: Vec<HashSet<String>>,
    stack: Vec<(usize, bool)>,
    next_scope: usize,
    collect: bool,
    found: Vec<Diagnostic>,
}

impl Checker<'_> {
    fn enter(&mut self, var_boundary: bool) {
        if self.collect {
            self.scopes.push(HashSet::new());
        }
        self.stack.push((self.next_scope, var_boundary));
        self.next_scope += 1;
    }

    fn bind(&mut self, name: &str, hoisted: bool) {
        if let Some(&(index, _)) = self
            .stack
            .iter()
            .rev()
            .find(|(_, var_boundary)| !hoisted || *var_boundary)
        {
            self.scopes[index].insert(name.to_owned());
        }
    }

    fn pattern(&mut self, pattern: &BindingPattern<'_>, hoisted: bool) {
        for identifier in pattern.get_binding_identifiers() {
            self.bind(identifier.name.as_str(), hoisted);
        }
    }

    fn unbound(&self, name: &str) -> bool {
        !self
            .stack
            .iter()
            .rev()
            .any(|(index, _)| self.scopes[*index].contains(name))
    }

    fn diagnostic(&mut self, span: Span, message: String) {
        self.found
            .push(self.source.at(Some(span.start as usize), message));
    }

    fn unavailable(&mut self, name: &str, span: Span) {
        let reachable = if self.agent_run {
            "tools.*, agents.run and models.classify"
        } else {
            "tools.* and models.classify"
        };
        self.diagnostic(span, format!("`{name}` is not available: a script has no modules, process, network or timers, and reaches the outside only through {reachable}"));
    }

    fn tool_schema(&self, member: &StaticMemberExpression<'_>) -> Option<&Value> {
        let name = member.property.name.as_str();
        self.tools
            .iter()
            .find(|(candidate, _)| candidate == name)
            .map(|(_, schema)| *schema)
    }

    fn global(&self, expr: &Expression<'_>, name: &str) -> bool {
        expr.without_parentheses().is_specific_id(name) && self.unbound(name)
    }
}

impl<'a> Visit<'a> for Checker<'_> {
    fn enter_scope(&mut self, flags: ScopeFlags, _: &Cell<Option<ScopeId>>) {
        self.enter(flags.is_top() || flags.is_class_static_block());
    }

    fn leave_scope(&mut self) {
        self.stack.pop();
    }

    fn enter_node(&mut self, kind: AstKind<'a>) {
        if !self.collect {
            return;
        }
        match kind {
            AstKind::Function(func) if func.is_function_declaration() => {
                if let Some(id) = &func.id {
                    self.bind(id.name.as_str(), false);
                }
            }
            AstKind::VariableDeclarator(decl) => {
                self.pattern(&decl.id, decl.kind == VariableDeclarationKind::Var)
            }
            AstKind::FormalParameter(param) => self.pattern(&param.pattern, false),
            AstKind::FormalParameterRest(param) => self.pattern(&param.rest.argument, false),
            AstKind::CatchParameter(param) => self.pattern(&param.pattern, false),
            _ => {}
        }
    }

    fn visit_function_body(&mut self, body: &FunctionBody<'a>) {
        // A parameter initializer cannot see declarations in its function body.
        self.enter(true);
        walk::walk_function_body(self, body);
        self.leave_scope();
    }

    fn visit_function(&mut self, func: &Function<'a>, flags: ScopeFlags) {
        // Name the inner function scope without leaking named expressions.
        let index = self.next_scope;
        walk::walk_function(self, func, flags);
        if self.collect
            && let Some(id) = &func.id
        {
            self.scopes[index].insert(id.name.to_string());
        }
    }

    fn visit_class(&mut self, class: &Class<'a>) {
        if self.collect
            && class.r#type == ClassType::ClassDeclaration
            && let Some(id) = &class.id
        {
            self.bind(id.name.as_str(), false);
        }
        self.visit_decorators(&class.decorators);
        self.enter(false);
        if self.collect
            && let Some(id) = &class.id
        {
            self.bind(id.name.as_str(), false);
        }
        if let Some(parent) = &class.super_class {
            self.visit_expression(parent);
        }
        self.visit_class_body(&class.body);
        self.leave_scope();
    }

    // Types are erased before the script runs, so names in them reach nothing.
    fn visit_ts_type(&mut self, _: &TSType<'a>) {}

    fn visit_unary_expression(&mut self, expr: &UnaryExpression<'a>) {
        if expr.operator != UnaryOperator::Typeof
            || !matches!(
                expr.argument.without_parentheses(),
                Expression::Identifier(_)
            )
        {
            walk::walk_unary_expression(self, expr);
        }
    }

    fn visit_identifier_reference(&mut self, id: &IdentifierReference<'a>) {
        let name = id.name.as_str();
        if !self.collect && self.unbound(name) {
            if UNAVAILABLE.contains(&name) {
                self.unavailable(name, id.span);
            } else if !self.agent_run && matches!(name, "agent" | "agents") {
                self.diagnostic(
                    id.span,
                    format!("`{name}` is not available: child agent execution is not enabled"),
                );
            }
        }
    }

    // TypeScript parses these anywhere and leaves the error to the module system.
    fn visit_module_declaration(&mut self, decl: &ModuleDeclaration<'a>) {
        if !self.collect {
            let name = if decl.is_import() { "import" } else { "export" };
            self.unavailable(name, decl.span());
        }
    }

    fn visit_import_expression(&mut self, expr: &ImportExpression<'a>) {
        if !self.collect {
            self.unavailable("import", expr.span);
        }
        walk::walk_import_expression(self, expr);
    }

    fn visit_static_member_expression(&mut self, member: &StaticMemberExpression<'a>) {
        if !self.collect
            && self.global(&member.object, "tools")
            && self.tool_schema(member).is_none()
        {
            let name = member.property.name.as_str();
            // Related tools by search first, then near spellings.
            let mut nearest = self
                .index
                .search(name, 3, None)
                .into_iter()
                .map(|at| self.tools[at].0.as_str())
                .collect::<Vec<_>>();
            let mut spelled = self
                .tools
                .iter()
                .map(|(candidate, _)| (distance(name, candidate), candidate.as_str()))
                .collect::<Vec<_>>();
            spelled.sort_by_key(|(distance, _)| *distance);
            for (_, candidate) in spelled {
                if !nearest.contains(&candidate) {
                    nearest.push(candidate);
                }
            }
            let suggestions = nearest
                .into_iter()
                .take(3)
                .map(|candidate| format!("tools.{candidate}"))
                .collect::<Vec<_>>()
                .join(", ");
            let suggestions = if suggestions.is_empty() {
                "(none)"
            } else {
                &suggestions
            };
            self.diagnostic(
                member.property.span,
                format!("tools.{name} does not exist; nearest callable tools: {suggestions}"),
            );
        }
        walk::walk_static_member_expression(self, member);
    }

    fn visit_call_expression(&mut self, call: &CallExpression<'a>) {
        if !self.collect
            && let Some(literal) = call
                .arguments
                .first()
                .and_then(Argument::as_expression)
                .map(Expression::without_parentheses)
            && let Expression::ObjectExpression(literal) = literal
        {
            let shape = match call.callee.without_parentheses() {
                Expression::Identifier(id)
                    if self.agent_run && id.name == "agent" && self.unbound("agent") =>
                {
                    Some((
                        "agent".to_owned(),
                        id.span,
                        Shape::closed(agent::KEYS, agent::REQUIRED),
                    ))
                }
                Expression::StaticMemberExpression(member) => {
                    let name = member.property.name.as_str();
                    let span = member.property.span;
                    if self.global(&member.object, "tools") {
                        self.tool_schema(member).map(|schema| {
                            (format!("tools.{name}"), span, Shape::from_schema(schema))
                        })
                    } else if self.agent_run
                        && name == "run"
                        && self.global(&member.object, "agents")
                    {
                        Some((
                            "agents.run".to_owned(),
                            span,
                            Shape::closed(agent::KEYS, agent::REQUIRED),
                        ))
                    } else if name == "classify" && self.global(&member.object, "models") {
                        Some((
                            "models.classify".to_owned(),
                            span,
                            Shape::closed(judge::KEYS, judge::KEYS),
                        ))
                    } else {
                        None
                    }
                }
                _ => None,
            };
            if let Some((name, span, shape)) = shape {
                let diagnostics = shape.diagnostics(&name, literal);
                for message in diagnostics {
                    self.diagnostic(span, message);
                }
            }
        }
        walk::walk_call_expression(self, call);
    }
}

struct Shape<'a> {
    keys: Vec<&'a str>,
    required: Vec<&'a str>,
    closed: bool,
}

impl<'a> Shape<'a> {
    fn closed(keys: &'a [&'a str], required: &'a [&'a str]) -> Self {
        Self {
            keys: keys.into(),
            required: required.into(),
            closed: true,
        }
    }

    fn from_schema(schema: &'a Value) -> Self {
        Self {
            keys: schema["properties"]
                .as_object()
                .into_iter()
                .flat_map(|p| p.keys().map(String::as_str))
                .collect(),
            required: schema["required"]
                .as_array()
                .into_iter()
                .flatten()
                .filter_map(Value::as_str)
                .collect(),
            closed: schema["additionalProperties"] == false,
        }
    }

    fn diagnostics(&self, call: &str, literal: &ObjectExpression<'_>) -> Vec<String> {
        let mut keys = Vec::new();
        let mut open = false;
        for property in &literal.properties {
            if let ObjectPropertyKind::ObjectProperty(property) = property
                && !property.computed
            {
                if let Some(name) = property.key.static_name() {
                    keys.push(name);
                }
            } else {
                open = true;
            }
        }
        let unknown = keys
            .iter()
            .map(|key| key.as_ref())
            .filter(|key| !self.keys.contains(key))
            .collect::<Vec<_>>();
        let mut found = Vec::new();
        if self.closed {
            let arguments = if self.keys.is_empty() {
                "no arguments".into()
            } else {
                self.keys.join(", ")
            };
            for key in &unknown {
                found.push(format!(
                    "{call}: unknown argument `{key}`; it takes {arguments}"
                ));
            }
        }
        if !open {
            let given = if !self.closed && !unknown.is_empty() {
                format!(" (given: {})", unknown.join(", "))
            } else {
                String::new()
            };
            for key in self
                .required
                .iter()
                .filter(|key| !keys.iter().any(|known| known == **key))
            {
                found.push(format!("{call}: missing required argument `{key}`{given}"));
            }
        }
        found
    }
}

fn distance(a: &str, b: &str) -> usize {
    let b = b.encode_utf16().collect::<Vec<_>>();
    let mut row = (0..=b.len()).collect::<Vec<_>>();
    for (index, a) in a.encode_utf16().enumerate() {
        let mut diagonal = row[0];
        row[0] = index + 1;
        for (column, &b) in b.iter().enumerate() {
            let above = row[column + 1];
            row[column + 1] = (above + 1)
                .min(row[column] + 1)
                .min(diagonal + usize::from(a != b));
            diagonal = above;
        }
    }
    row[b.len()]
}
