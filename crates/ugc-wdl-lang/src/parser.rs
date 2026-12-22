//! Entry point for parsing a document, following miniwdl's `parse_document`
//! (`WDL/_parser.py`).

use crate::Version;
use crate::ast::{Comment, Decl, Document, Expr};
use crate::error::{Error, ErrorKind, Pos};
use crate::py;
use crate::transform::{DocBuilder, V};
use crate::{lalr, tables};

/// Parse a WDL document, choosing the grammar the way miniwdl's `parse_document`
/// does: `version` overrides, else the first non-blank, non-comment line's
/// `version ...` statement, else draft-2.
///
/// WDL 1.0, 1.1, 1.2 and `development` are supported; draft-2 returns an error.
pub fn parse_document(text: &str, version: Option<Version>) -> Result<Document, Error> {
    let origin = Pos::default();
    if py::strip(text).is_empty() {
        return Ok(Document {
            pos: origin,
            version: version.unwrap_or(Version::Draft2),
            declared_version: None,
            imports: vec![],
            structs: vec![],
            tasks: vec![],
            workflow: None,
            comments: vec![],
        });
    }
    let declared_version = declared_version(text);
    let version = match version {
        Some(v) => v,
        None => match &declared_version {
            None => Version::Draft2,
            Some(name) => Version::from_name(name).ok_or_else(|| {
                let choices: Vec<&str> = Version::ALL.iter().map(|v| v.name()).collect();
                Error::new(
                    ErrorKind::Syntax,
                    origin,
                    format!(
                        "unknown WDL version {name}; choices: {}",
                        choices.join(", ")
                    ),
                )
            })?,
        },
    };
    let grammar = grammar(version, Start::Document)?;
    let source = with_newline(text);
    let mut builder = DocBuilder {
        version,
        keywords: true,
    };
    let (value, comments) = lalr::parse(grammar, &source, &mut builder)?;
    match value {
        V::Document(mut doc) => {
            doc.version = version;
            doc.declared_version = declared_version;
            doc.comments = comments
                .into_iter()
                .map(|t| Comment {
                    pos: t.pos,
                    text: t.text.to_string(),
                })
                .collect();
            Ok(doc)
        }
        V::Err(e) => Err(e),
        _ => unreachable!("the start symbol is a document"),
    }
}

/// Parse one of miniwdl's built-in downloader tasks, which miniwdl parses as
/// `development`: here with the WDL 1.1 grammar plus the `Directory` type, and
/// as WDL 1.1 otherwise.
pub fn parse_downloader(text: &str) -> Result<Document, Error> {
    let grammar = grammar(Version::V1_1, Start::Document)?;
    let source = with_newline(text);
    let mut builder = DocBuilder {
        version: Version::Development,
        keywords: true,
    };
    match lalr::parse(grammar, &source, &mut builder)?.0 {
        V::Document(mut doc) => {
            doc.version = Version::V1_1;
            Ok(doc)
        }
        V::Err(e) => Err(e),
        _ => unreachable!("the start symbol is a document"),
    }
}

/// Parse a standalone expression (miniwdl's `parse_expr`), as `miniwdl eval` does.
/// Unlike in a document, keywords may be used as names.
pub fn parse_expr(text: &str, version: Version) -> Result<Expr, Error> {
    let grammar = grammar(version, Start::Expr)?;
    let source = with_newline(text);
    let mut builder = DocBuilder {
        version,
        keywords: false,
    };
    match lalr::parse(grammar, &source, &mut builder)?.0 {
        V::Expr(e) => Ok(e),
        V::Err(e) => Err(e),
        _ => unreachable!("the start symbol is an expression"),
    }
}

/// Parse a declaration with a value, such as `Int n = 42` (miniwdl's
/// `parse_bound_decl`), as `miniwdl eval` does.
pub fn parse_bound_decl(text: &str, version: Version) -> Result<Decl, Error> {
    let grammar = grammar(version, Start::BoundDecl)?;
    let source = with_newline(text);
    let mut builder = DocBuilder {
        version,
        keywords: true,
    };
    match lalr::parse(grammar, &source, &mut builder)?.0 {
        V::Decl(d) => Ok(d),
        V::Err(e) => Err(e),
        _ => unreachable!("the start symbol is a declaration"),
    }
}

#[derive(Clone, Copy)]
enum Start {
    Document,
    Expr,
    BoundDecl,
}

fn grammar(version: Version, start: Start) -> Result<&'static lalr::Grammar, Error> {
    use tables::*;
    Ok(match (version, start) {
        (Version::V1_0, Start::Document) => &V1_0,
        (Version::V1_0, Start::Expr) => &V1_0_EXPR,
        (Version::V1_0, Start::BoundDecl) => &V1_0_DECL,
        (Version::V1_1, Start::Document) => &V1_1,
        (Version::V1_1, Start::Expr) => &V1_1_EXPR,
        (Version::V1_1, Start::BoundDecl) => &V1_1_DECL,
        (Version::V1_2 | Version::Development, Start::Document) => &V1_2,
        (Version::V1_2 | Version::Development, Start::Expr) => &V1_2_EXPR,
        (Version::V1_2 | Version::Development, Start::BoundDecl) => &V1_2_DECL,
        _ => {
            return Err(Error::new(
                ErrorKind::Syntax,
                Pos::default(),
                format!("WDL version {version} is not supported yet"),
            ));
        }
    })
}

/// miniwdl appends a newline for Lark if the text doesn't end with one.
fn with_newline(text: &str) -> String {
    let mut source = text.to_string();
    if !source.ends_with('\n') {
        source.push('\n');
    }
    source
}

/// The version a document declares: what follows `version ` on its first line
/// that isn't blank or a comment.
pub fn declared_version(text: &str) -> Option<String> {
    let line = text
        .split('\n')
        .map(py::strip)
        .find(|line| !line.is_empty() && !line.starts_with('#'))?;
    line.strip_prefix("version ").map(str::to_string)
}
