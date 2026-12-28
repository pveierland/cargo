//! Lex only frozen sources. Follow both sides of cfg, and decline syntax
//! that can generate tokens, change name resolution or redirect a module
//! in a way we do not model. Never try to strip comments or strings by hand.

use std::path::{Path, PathBuf};
use std::rc::Rc;

use proc_macro2::{Delimiter, TokenStream, TokenTree as Token};

pub(super) enum Input {
    Module(PathBuf),
    Source(PathBuf),
    Data(PathBuf),
}

#[derive(Default)]
pub(super) struct Syntax {
    // An import in one module can change the meaning of a macro in another.
    imports: bool,
    macros: bool,
}

fn punct(token: &Token, ch: char) -> bool {
    matches!(token, Token::Punct(p) if p.as_char() == ch)
}

fn ident(token: &Token) -> Option<String> {
    let Token::Ident(id) = token else { return None };
    let name = id.to_string();
    Some(name.strip_prefix("r#").unwrap_or(&name).to_owned())
}

fn literal(token: &Token) -> Option<PathBuf> {
    let Token::Literal(value) = token else {
        return None;
    };
    let value = value.to_string();
    let value = value.strip_prefix('"')?.strip_suffix('"')?;
    value
        .split('/')
        .all(|part| {
            !part.is_empty()
                && !part.starts_with('.')
                && part
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.'))
        })
        .then(|| PathBuf::from(value))
}

fn builtin(name: &str) -> bool {
    matches!(
        name,
        "include"
            | "include_str"
            | "include_bytes"
            | "assert"
            | "assert_eq"
            | "assert_ne"
            | "debug_assert"
            | "debug_assert_eq"
            | "debug_assert_ne"
            | "matches"
            | "format"
            | "format_args"
            | "print"
            | "println"
            | "eprint"
            | "eprintln"
            | "write"
            | "writeln"
            | "panic"
            | "unreachable"
            | "todo"
            | "unimplemented"
            | "vec"
            | "concat"
            | "stringify"
            | "cfg"
            | "file"
            | "line"
            | "column"
            | "module_path"
            | "compile_error"
    )
}

// Only the bound name can shadow a built-in. A direct super::* reaches
// the parent module, whose imports and macro definitions are checked by
// this same crate-wide scan. Other globs may import dependency re-exports.
fn simple_import(tokens: &[Token]) -> bool {
    if matches!(tokens, [Token::Ident(id), a, b, star]
        if id == "super" && punct(a, ':') && punct(b, ':') && punct(star, '*'))
    {
        return true;
    }
    let mut stack = vec![tokens.to_vec()];
    while let Some(tokens) = stack.pop() {
        for item in tokens.split(|t| punct(t, ',')) {
            let Some((last, path)) = item.split_last() else {
                continue;
            };
            if !path
                .iter()
                .all(|t| matches!(t, Token::Ident(_)) || punct(t, ':'))
            {
                return false;
            }
            match last {
                Token::Group(group) if group.delimiter() == Delimiter::Brace => {
                    stack.push(group.stream().into_iter().collect())
                }
                // Grouped self binds the parent path's last component.
                Token::Ident(_)
                    if ident(last).is_some_and(|name| name != "self" && !builtin(&name)) => {}
                _ => return false,
            }
        }
    }
    true
}

// Require #[path = "..."] immediately followed by a file module. No
// intervening attributes, macro expansion, inline modules or inner paths.
fn explicit_module(args: &[Token], rest: &mut &[Token]) -> Option<PathBuf> {
    let [_, eq, value] = args else { return None };
    if !punct(eq, '=') {
        return None;
    }
    if ident(rest.first()?).as_deref() == Some("pub") {
        *rest = &rest[1..];
        if matches!(rest.first(), Some(Token::Group(g)) if g.delimiter() == Delimiter::Parenthesis)
        {
            *rest = &rest[1..];
        }
    }
    if ident(rest.first()?).as_deref() != Some("mod")
        || ident(rest.get(1)?).is_none()
        || !punct(rest.get(2)?, ';')
    {
        return None;
    }
    *rest = &rest[3..];
    literal(value)
}

impl Syntax {
    pub(super) fn inputs(
        &mut self,
        source: &[u8],
        file: &Path,
        parent: Option<&Path>,
    ) -> Option<Vec<Input>> {
        let source = std::str::from_utf8(source).ok()?;
        // rustc can discard a shebang or frontmatter before lexing. A quote
        // inside the discarded text could hide a module. C strings can tokenize
        // differently across editions. Do not assume an edition here.
        if source
            .trim_start_matches(crate::util::frontmatter::is_whitespace)
            .starts_with("---")
            || source.starts_with('\u{feff}')
            || source.starts_with("#!") && !source.starts_with("#![")
        {
            return None;
        }
        let stream: TokenStream = source.parse().ok()?;
        let mut inputs = Vec::new();
        let mut stack = vec![(stream, parent.map(Rc::<Path>::from), 0)];
        while let Some((stream, module, depth)) = stack.pop() {
            if depth > 128 {
                return None;
            }
            let tokens: Vec<_> = stream.into_iter().collect();
            let mut rest = tokens.as_slice();
            while let Some((token, tail)) = rest.split_first() {
                if inputs.len() >= super::library::MAX_FILES {
                    return None;
                }
                let previous = &tokens[..tokens.len() - rest.len()];
                rest = tail;
                if let Token::Group(group) = token {
                    stack.push((group.stream(), module.clone(), depth + 1));
                    continue;
                }
                if let Token::Literal(value) = token
                    && value.to_string().starts_with('c')
                {
                    return None;
                }
                if punct(token, '#') {
                    let inner = punct(rest.first()?, '!');
                    let Token::Group(attr) = rest.get(usize::from(inner))? else {
                        return None;
                    };
                    if attr.delimiter() != Delimiter::Bracket {
                        return None;
                    }
                    rest = &rest[usize::from(inner) + 1..];
                    let args: Vec<_> = attr.stream().into_iter().collect();
                    match ident(args.first()?)?.as_str() {
                        "path" if !inner && depth == 0 && module.is_some() => {
                            let path = explicit_module(&args, &mut rest)?;
                            inputs.push(Input::Source(file.parent()?.join(path)));
                        }
                        "allow" | "warn" | "deny" | "forbid" | "cfg" | "derive" | "doc"
                        | "inline" | "cold" | "repr" | "default" | "non_exhaustive"
                        | "must_use" | "deprecated" | "test" | "ignore" | "should_panic"
                        | "no_std" | "track_caller" => {
                            stack.push((attr.stream(), None, depth + 1));
                        }
                        _ => return None,
                    }
                    continue;
                }
                let Some(name) = ident(token) else { continue };
                match name.as_str() {
                    "macro" | "macro_rules" | "extern" => return None,
                    "use" => {
                        let end = rest.iter().take(256).position(|t| punct(t, ';'))?;
                        self.imports |= !simple_import(&rest[..end]);
                    }
                    "mod" => {
                        let name = ident(rest.first()?)?;
                        if !name.is_ascii() || name.len() > 255 {
                            return None;
                        }
                        let dir = module.as_ref()?.join(name);
                        match rest.get(1)? {
                            Token::Group(body) if body.delimiter() == Delimiter::Brace => {
                                stack.push((body.stream(), Some(dir.into()), depth + 1))
                            }
                            end if punct(end, ';') => inputs.push(Input::Module(dir)),
                            _ => return None,
                        }
                        rest = &rest[2..];
                    }
                    _ if rest.first().is_some_and(|t| punct(t, '!')) => {
                        // In `if !(...)` the bang is unary. Raw identifiers
                        // such as r#if may still name a macro.
                        if matches!(token, Token::Ident(id) if id == "if" || id == "while" || id == "return" || id == "match" || id == "break")
                        {
                            continue;
                        }
                        let Some(Token::Group(args)) = rest.get(1) else {
                            // No macro argument group, as in !x and -> !.
                            continue;
                        };
                        // Even a dependency with no invocations of its own
                        // can re-export include! under a different name.
                        if !builtin(&name)
                            || matches!(previous, [.., a, b] if punct(a, ':') && punct(b, ':'))
                        {
                            return None;
                        }
                        self.macros = true;
                        if matches!(name.as_str(), "include" | "include_str" | "include_bytes") {
                            let args: Vec<_> = args.stream().into_iter().collect();
                            let path = file.parent()?.join(literal(args.first()?)?);
                            if args.len() != 1 && !(args.len() == 2 && punct(&args[1], ',')) {
                                return None;
                            }
                            inputs.push(if name == "include" {
                                Input::Source(path)
                            } else {
                                Input::Data(path)
                            });
                            rest = &rest[2..];
                        }
                    }
                    _ => {}
                }
            }
        }
        (!self.imports || !self.macros).then_some(inputs)
    }
}
