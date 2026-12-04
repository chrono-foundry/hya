//! TypeScript erasure in place: type-only syntax becomes spaces, so the
//! JavaScript QuickJS runs keeps every line and column of the source, and
//! diagnostics and call-site lines need no mapping. Syntax with runtime
//! meaning (enums, namespaces, parameter properties, decorators) is refused.

use oxc_ast::ast::*;
use oxc_ast_visit::{Visit, walk};
use oxc_span::{GetSpan, Span};
use oxc_syntax::scope::ScopeFlags;

/// Erase the type-only syntax of `program`, parsed from `text`.
///
/// # Errors
/// The offset and message of each construct that cannot be erased.
pub(crate) fn erase(program: &Program<'_>, text: &str) -> Result<String, Vec<(u32, String)>> {
    let mut eraser = Eraser {
        text,
        blanks: Vec::new(),
        refused: Vec::new(),
    };
    eraser.visit_program(program);
    if !eraser.refused.is_empty() {
        return Err(eraser.refused);
    }
    let mut blank = vec![false; text.len()];
    let mut semicolons = Vec::new();
    for &(start, end, statement) in &eraser.blanks {
        blank[start as usize..end as usize].fill(true);
        // An erased statement leaves an empty statement, so the code around
        // it cannot join across the gap by automatic semicolon insertion.
        if statement {
            semicolons.push(start as usize);
        }
    }
    // Each blanked character becomes as many spaces as it has bytes, so every
    // offset, line, and column stays where it was.
    let mut erased = String::with_capacity(text.len());
    for (offset, ch) in text.char_indices() {
        if semicolons.contains(&offset) {
            erased.push(';');
            erased.extend(std::iter::repeat_n(' ', ch.len_utf8() - 1));
        } else if blank[offset] && !matches!(ch, '\n' | '\r' | '\u{2028}' | '\u{2029}') {
            erased.extend(std::iter::repeat_n(' ', ch.len_utf8()));
        } else {
            erased.push(ch);
        }
    }
    Ok(erased)
}

const CLASS_MODIFIERS: &str = "TypeScript class modifiers (`public`, `private`, `protected`, `readonly`, `override`, `abstract`, parameter properties) change emitted code and are not supported in scripts; use plain class fields";

struct Eraser<'t> {
    text: &'t str,
    blanks: Vec<(u32, u32, bool)>,
    refused: Vec<(u32, String)>,
}

impl Eraser<'_> {
    fn blank(&mut self, span: Span) {
        self.blanks.push((span.start, span.end, false));
    }

    fn statement(&mut self, span: Span) {
        self.blanks.push((span.start, span.end, true));
    }

    fn refuse(&mut self, span: Span, message: impl Into<String>) {
        self.refused.push((span.start, message.into()));
    }

    /// Blank `annotation` together with a `?` or `!` marker right before it.
    fn annotation(&mut self, annotation: &TSTypeAnnotation<'_>) {
        let before = self.text[..annotation.span.start as usize].trim_end();
        let start = if before.ends_with(['?', '!']) {
            before.len() - 1
        } else {
            annotation.span.start as usize
        };
        self.blanks.push((start as u32, annotation.span.end, false));
    }

    /// Blank a `?` or `!` marker that follows `after` (past a computed key's `]`).
    fn marker(&mut self, after: u32) {
        let rest = &self.text[after as usize..];
        let skipped = rest.len() - rest.trim_start_matches([' ', '\t', ']']).len();
        if rest[skipped..].starts_with(['?', '!']) {
            let at = after + skipped as u32;
            self.blanks.push((at, at + 1, false));
        }
    }
}

impl<'a> Visit<'a> for Eraser<'_> {
    fn visit_ts_type_annotation(&mut self, it: &TSTypeAnnotation<'a>) {
        self.annotation(it);
    }

    fn visit_ts_type_parameter_declaration(&mut self, it: &TSTypeParameterDeclaration<'a>) {
        self.blank(it.span);
    }

    fn visit_ts_type_parameter_instantiation(&mut self, it: &TSTypeParameterInstantiation<'a>) {
        self.blank(it.span);
    }

    fn visit_ts_interface_declaration(&mut self, it: &TSInterfaceDeclaration<'a>) {
        self.statement(it.span);
    }

    fn visit_ts_type_alias_declaration(&mut self, it: &TSTypeAliasDeclaration<'a>) {
        self.statement(it.span);
    }

    fn visit_ts_module_declaration(&mut self, it: &TSModuleDeclaration<'a>) {
        if it.declare {
            self.statement(it.span);
        } else {
            self.refuse(
                it.span,
                "`namespace` creates a runtime object and is not supported in scripts; use a plain object",
            );
        }
    }

    fn visit_ts_global_declaration(&mut self, it: &TSGlobalDeclaration<'a>) {
        self.statement(it.span);
    }

    fn visit_ts_enum_declaration(&mut self, it: &TSEnumDeclaration<'a>) {
        if it.declare {
            self.statement(it.span);
        } else {
            self.refuse(
                it.span,
                "`enum` creates a runtime object and is not supported in scripts; use a plain object or a union of string literals",
            );
        }
    }

    fn visit_ts_import_equals_declaration(&mut self, it: &TSImportEqualsDeclaration<'a>) {
        self.refuse(it.span, "`import =` is not supported in scripts");
    }

    fn visit_ts_export_assignment(&mut self, it: &TSExportAssignment<'a>) {
        self.refuse(it.span, "`export =` is not supported in scripts");
    }

    fn visit_ts_namespace_export_declaration(&mut self, it: &TSNamespaceExportDeclaration<'a>) {
        self.refuse(it.span, "`export as namespace` is not supported in scripts");
    }

    fn visit_decorator(&mut self, it: &Decorator<'a>) {
        self.refuse(it.span, "decorators are not supported in scripts");
    }

    fn visit_ts_as_expression(&mut self, it: &TSAsExpression<'a>) {
        self.blank(Span::new(it.expression.span().end, it.span.end));
        self.visit_expression(&it.expression);
    }

    fn visit_ts_satisfies_expression(&mut self, it: &TSSatisfiesExpression<'a>) {
        self.blank(Span::new(it.expression.span().end, it.span.end));
        self.visit_expression(&it.expression);
    }

    fn visit_ts_type_assertion(&mut self, it: &TSTypeAssertion<'a>) {
        self.blank(Span::new(it.span.start, it.expression.span().start));
        self.visit_expression(&it.expression);
    }

    fn visit_ts_non_null_expression(&mut self, it: &TSNonNullExpression<'a>) {
        self.blank(Span::new(it.span.end - 1, it.span.end));
        self.visit_expression(&it.expression);
    }

    fn visit_ts_this_parameter(&mut self, it: &TSThisParameter<'a>) {
        // `this: T` is followed by the other parameters' comma, if any.
        let rest = &self.text[it.span.end as usize..];
        let comma = rest.trim_start();
        let end = if comma.starts_with(',') {
            it.span.end + (rest.len() - comma.len()) as u32 + 1
        } else {
            it.span.end
        };
        self.blank(Span::new(it.span.start, end));
    }

    fn visit_variable_declaration(&mut self, it: &VariableDeclaration<'a>) {
        if it.declare {
            self.statement(it.span);
        } else {
            walk::walk_variable_declaration(self, it);
        }
    }

    fn visit_formal_parameter(&mut self, it: &FormalParameter<'a>) {
        if it.accessibility.is_some() || it.readonly || it.r#override {
            self.refuse(it.span, CLASS_MODIFIERS);
            return;
        }
        if it.optional && it.type_annotation.is_none() {
            self.marker(it.pattern.span().end);
        }
        walk::walk_formal_parameter(self, it);
    }

    fn visit_function(&mut self, it: &Function<'a>, flags: ScopeFlags) {
        if it.declare || it.r#type == FunctionType::TSDeclareFunction {
            self.statement(it.span);
        } else {
            walk::walk_function(self, it, flags);
        }
    }

    fn visit_class(&mut self, it: &Class<'a>) {
        if it.declare {
            self.statement(it.span);
            return;
        }
        if it.r#abstract {
            self.refuse(it.span, CLASS_MODIFIERS);
            return;
        }
        if let (Some(first), Some(last)) = (it.implements.first(), it.implements.last())
            && let Some(keyword) = self.text[..first.span.start as usize].rfind("implements")
        {
            self.blank(Span::new(keyword as u32, last.span.end));
        }
        walk::walk_class(self, it);
    }

    fn visit_ts_class_implements(&mut self, _: &TSClassImplements<'a>) {}

    fn visit_ts_index_signature(&mut self, it: &TSIndexSignature<'a>) {
        self.statement(it.span);
    }

    fn visit_method_definition(&mut self, it: &MethodDefinition<'a>) {
        if it.r#type == MethodDefinitionType::TSAbstractMethodDefinition
            || it.accessibility.is_some()
            || it.r#override
        {
            self.refuse(it.span, CLASS_MODIFIERS);
            return;
        }
        if it.value.body.is_none() {
            // An overload signature.
            self.statement(it.span);
            return;
        }
        if it.optional {
            self.marker(it.key.span().end);
        }
        walk::walk_method_definition(self, it);
    }

    fn visit_property_definition(&mut self, it: &PropertyDefinition<'a>) {
        if it.declare {
            self.statement(it.span);
            return;
        }
        if it.r#type == PropertyDefinitionType::TSAbstractPropertyDefinition
            || it.accessibility.is_some()
            || it.readonly
            || it.r#override
        {
            self.refuse(it.span, CLASS_MODIFIERS);
            return;
        }
        if (it.optional || it.definite) && it.type_annotation.is_none() {
            self.marker(it.key.span().end);
        }
        walk::walk_property_definition(self, it);
    }

    fn visit_accessor_property(&mut self, it: &AccessorProperty<'a>) {
        self.refuse(it.span, "`accessor` fields are not supported in scripts");
    }
}
