//! Syntax-aware extraction. Keep parsing local to the supplied file contents.
use super::relations::is_valid_ident;
use super::symbols::{is_test_file, Scan};
use super::SymbolSpan;
use tree_sitter::{Node, Parser, Tree};

fn parse(path: &str, text: &str) -> Option<Tree> {
    let grammar = match path.rsplit_once('.')?.1 {
        "rs" => tree_sitter_rust::LANGUAGE,
        "ts" | "mts" | "cts" => tree_sitter_typescript::LANGUAGE_TYPESCRIPT,
        "tsx" => tree_sitter_typescript::LANGUAGE_TSX,
        "js" | "jsx" | "mjs" | "cjs" => tree_sitter_javascript::LANGUAGE,
        "py" => tree_sitter_python::LANGUAGE,
        "go" => tree_sitter_go::LANGUAGE,
        _ => return None,
    };
    let mut parser = Parser::new();
    parser.set_language(&grammar.into()).ok()?;
    parser.parse(text, None)
}

// Iterative preorder keeps deeply nested and partially recovered trees off the call stack.
fn walk(tree: &Tree, mut visit: impl FnMut(Node<'_>)) {
    let mut cursor = tree.walk();
    loop {
        let node = cursor.node();
        if node.is_named()
            && !matches!(
                node.kind(),
                "comment"
                    | "line_comment"
                    | "block_comment"
                    | "string"
                    | "template_string"
                    | "string_literal"
                    | "raw_string_literal"
                    | "interpreted_string_literal"
                    | "char_literal"
            )
        {
            visit(node);
            if cursor.goto_first_child() {
                continue;
            }
        }
        while !cursor.goto_next_sibling() {
            if !cursor.goto_parent() {
                return;
            }
        }
    }
}

fn test_attribute(mut item: Node<'_>, text: &str) -> Option<usize> {
    while let Some(prev) = item.prev_named_sibling() {
        match prev.kind() {
            "line_comment" | "block_comment" => (),
            "attribute_item" => {
                let attr: String = text.get(prev.byte_range())?.split_whitespace().collect();
                if matches!(attr.as_str(), "#[test]" | "#[cfg(test)]")
                    || attr.ends_with("::test]")
                    || attr.starts_with("#[tokio::test(")
                    || attr.starts_with("#[async_std::test(")
                {
                    return Some(prev.start_position().row);
                }
            }
            _ => break,
        }
        item = prev;
    }
    None
}

fn top_level(mut node: Node<'_>) -> bool {
    while let Some(parent) = node.parent() {
        match parent.kind() {
            "program" => return true,
            "export_statement" | "ambient_declaration" => node = parent,
            _ => return false,
        }
    }
    false
}

fn declaration<'a>(node: Node<'_>, text: &'a str) -> Option<(&'static str, &'a str)> {
    let kind = match node.kind() {
        "function_item" | "function_signature_item" => "fn",
        "struct_item" => "struct",
        "enum_item" => "enum",
        "trait_item" => "trait",
        "type_item" | "associated_type" | "type_alias_declaration" | "type_spec" | "type_alias" => {
            "type"
        }
        "const_item" => "const",
        "impl_item" => {
            let body = node.child_by_field_name("body")?;
            let header = text
                .get(node.start_byte()..body.start_byte())?
                .strip_prefix("impl")?
                .trim();
            return Some(("impl", header));
        }
        "function_definition" => "def",
        "class_definition" => "class",
        "method_declaration" => "func",
        "function_declaration" if node.parent()?.kind() == "source_file" => "func",
        "function_declaration" | "generator_function_declaration" | "function_signature"
            if top_level(node) =>
        {
            "function"
        }
        "class_declaration" | "abstract_class_declaration" if top_level(node) => "class",
        "interface_declaration" if top_level(node) => "interface",
        "variable_declarator" => {
            let decl = node.parent()?;
            if decl.child(0)?.kind() != "const"
                || !top_level(decl)
                || node.child_by_field_name("name")?.kind() != "identifier"
            {
                return None;
            }
            "const"
        }
        _ => return None,
    };
    Some((
        kind,
        text.get(node.child_by_field_name("name")?.byte_range())?,
    ))
}

pub(super) fn extract_ast_symbols(path: &str, text: &str) -> Option<Scan> {
    let tree = parse(path, text)?;
    let mut test_lines = vec![is_test_file(path); text.lines().count()];
    let mut symbols = Vec::new();
    walk(&tree, |node| {
        let start = node.start_position().row;
        let end = node.end_position();
        let end_line = (end.row + usize::from(end.column != 0)).min(test_lines.len());
        if start >= end_line {
            return;
        }
        let decl = declaration(node, text);
        if path.ends_with(".rs") && (decl.is_some() || node.kind() == "mod_item") {
            if let Some(first) = test_attribute(node, text) {
                test_lines[first..end_line].fill(true);
            }
        }
        let Some((kind, name)) = decl else { return };
        if name.is_empty() {
            return;
        }
        if (kind == "def" && name.starts_with("test_"))
            || (kind == "func" && name.starts_with("Test"))
        {
            test_lines[start..end_line].fill(true);
        }
        symbols.push(SymbolSpan {
            name: format!("{kind} {name}"),
            start_line: start + 1,
            end_line,
            is_test: test_lines[start],
        });
    });
    Some(Scan {
        symbols,
        test_lines,
    })
}

/// Stream occurrences into the same precedence and ordering logic as the fallback.
pub(super) fn extract_ast_relations(
    path: &str,
    text: &str,
    mut emit: impl FnMut(u32, &str, bool),
) -> Option<()> {
    let tree = parse(path, text)?;
    let mut import_end = 0;
    walk(&tree, |node| match node.kind() {
        "use_declaration" | "import_statement" | "import_from_statement" | "import_declaration" => {
            import_end = node.end_byte()
        }
        "export_statement" if node.child_by_field_name("source").is_some() => {
            import_end = node.end_byte()
        }
        "identifier"
        | "type_identifier"
        | "field_identifier"
        | "property_identifier"
        | "shorthand_property_identifier"
        | "shorthand_property_identifier_pattern"
        | "package_identifier"
            if node.child_count() == 0 =>
        {
            if let Some(ident) = text.get(node.byte_range()).filter(|s| is_valid_ident(s)) {
                emit(
                    (node.start_position().row + 1) as u32,
                    ident,
                    node.start_byte() < import_end,
                );
            }
        }
        _ => (),
    });
    Some(())
}
