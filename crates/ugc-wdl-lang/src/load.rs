//! Loading a document with its imports and type-checking it, as miniwdl's
//! `WDL.load` does with the `miniwdl` command line's import rules.

use std::rc::Rc;

use crate::check::check_document;
use crate::digest::{Source, task_digest, workflow_digest};
use crate::error::{Error, Pos};
use crate::http::{self, DownloadError};
use crate::parser::{declared_version, parse_document, parse_downloader};
use crate::py::{self, abspath, dirname, join, path_really_within};
use crate::typed;

/// How to find and check documents.
#[derive(Debug, Clone)]
pub struct LoadOptions {
    /// Directories to search for imports (`--path`), in the order given.
    pub path: Vec<String>,
    /// Check optional (`?`) and nonempty (`+`) quantifiers strictly; false for
    /// `--no-quant-check`.
    pub check_quant: bool,
    /// How deep imports may nest.
    pub import_max_depth: u32,
    /// Deny imports from outside the main document's directory and `path`
    /// (`--no-outside-imports`).
    pub no_outside_imports: bool,
}

impl Default for LoadOptions {
    fn default() -> Self {
        LoadOptions {
            path: Vec::new(),
            check_quant: true,
            import_max_depth: 10,
            no_outside_imports: false,
        }
    }
}

/// Why a document didn't load, mirroring the exceptions miniwdl raises.
#[derive(Debug)]
pub enum LoadError {
    /// Errors in a document's content.
    Invalid(Box<InvalidDocument>),
    /// An imported document didn't load (miniwdl's `ImportError`).
    Import(Box<ImportFailure>),
    /// No file was found for the URI, given here as miniwdl reports it.
    NotFound(String),
    /// A document's URL didn't download.
    Download(DownloadError),
    /// Any other failure to read a document, with the message miniwdl gives.
    Other(String),
}

/// A document that failed to parse or type-check.
#[derive(Debug)]
pub struct InvalidDocument {
    /// The document's URI, as it was given or imported.
    pub uri: String,
    /// The document's absolute path.
    pub abspath: String,
    pub source: String,
    /// The version the document declares, if any.
    pub declared_version: Option<String>,
    /// A syntax error, or one or more validation errors sorted by position. A
    /// single error of a fatal kind ([`crate::ErrorKind::is_fatal`]) is a failure
    /// miniwdl doesn't report as a problem with the document.
    pub errors: Vec<Error>,
}

#[derive(Debug)]
pub struct ImportFailure {
    /// URI of the importing document.
    pub uri: String,
    /// Absolute path of the importing document.
    pub abspath: String,
    /// Position of the `import` statement.
    pub pos: Pos,
    /// The URI being imported.
    pub import_uri: String,
    pub message: Option<String>,
    /// Why the imported document didn't load.
    pub cause: Option<LoadError>,
}

impl ImportFailure {
    /// miniwdl's message for the failure, e.g. `Failed to import lib.wdl`.
    pub fn message(&self) -> String {
        match &self.message {
            Some(m) => format!("Failed to import {}, {m}", self.import_uri),
            None => format!("Failed to import {}", self.import_uri),
        }
    }
}

/// Parse and type-check one of miniwdl's built-in downloader tasks (see
/// [`parse_downloader`]), named `uri`.
pub fn load_downloader(uri: &str, source: &str) -> Result<Rc<typed::Document>, Vec<Error>> {
    let doc = parse_downloader(source).map_err(|e| vec![e])?;
    let checked = check_document(&doc, &[], true)?;
    let digest_source = Source::new(source, &doc.comments, None);
    for task in &checked.tasks {
        let _ = task.digest.set(task_digest(&digest_source, task));
    }
    Ok(Rc::new(typed::Document {
        uri: uri.to_string(),
        abspath: uri.to_string(),
        source: source.to_string(),
        pos: doc.pos,
        version: doc.version,
        declared_version: None,
        imports: Vec::new(),
        struct_typedefs: checked.struct_typedefs,
        tasks: checked.tasks,
        workflow: checked.workflow,
        comments: doc.comments,
    }))
}

/// Parse and type-check a document given as text, which imports nothing
/// (miniwdl's `parse_document` and `typecheck`), named `uri`.
pub fn load_text(uri: &str, source: &str) -> Result<Rc<typed::Document>, Vec<Error>> {
    let doc = parse_document(source, None).map_err(|e| vec![e])?;
    let checked = check_document(&doc, &[], true)?;
    let digest_source = Source::new(source, &doc.comments, doc.declared_version.as_deref());
    for task in &checked.tasks {
        let _ = task.digest.set(task_digest(&digest_source, task));
    }
    if let Some(wf) = &checked.workflow {
        let _ = wf.digest.set(workflow_digest(&digest_source, wf));
    }
    Ok(Rc::new(typed::Document {
        uri: uri.to_string(),
        abspath: uri.to_string(),
        source: source.to_string(),
        pos: doc.pos,
        version: doc.version,
        declared_version: doc.declared_version,
        imports: Vec::new(),
        struct_typedefs: checked.struct_typedefs,
        tasks: checked.tasks,
        workflow: checked.workflow,
        comments: doc.comments,
    }))
}

/// Read, parse and type-check a document and the documents it imports.
pub fn load(uri: &str, options: &LoadOptions) -> Result<Rc<typed::Document>, LoadError> {
    let mut loader = Loader {
        options,
        top_dir: None,
    };
    loader.load(uri, None, options.import_max_depth)
}

struct Loader<'o> {
    options: &'o LoadOptions,
    /// Directory of the main document, for `no_outside_imports`.
    top_dir: Option<String>,
}

impl Loader<'_> {
    fn load(
        &mut self,
        uri: &str,
        importer: Option<&str>,
        max_depth: u32,
    ) -> Result<Rc<typed::Document>, LoadError> {
        let uri = if uri == "-" { "/dev/stdin" } else { uri };
        let (source, abspath) = self.read_source(uri, importer)?;
        let invalid = |source: String, errors: Vec<Error>| {
            LoadError::Invalid(Box::new(InvalidDocument {
                uri: uri.to_string(),
                abspath: abspath.clone(),
                declared_version: declared_version(&source),
                source,
                errors,
            }))
        };
        let doc = match parse_document(&source, None) {
            Ok(doc) => doc,
            Err(e) => return Err(invalid(source, vec![e])),
        };
        let mut imports = Vec::new();
        for imp in &doc.imports {
            let failure = |message: Option<&str>, cause: Option<LoadError>| {
                LoadError::Import(Box::new(ImportFailure {
                    uri: uri.to_string(),
                    abspath: abspath.clone(),
                    pos: imp.pos,
                    import_uri: imp.uri.clone(),
                    message: message.map(str::to_string),
                    cause,
                }))
            };
            if max_depth <= 1 {
                return Err(failure(
                    Some("exceeded import_max_depth; circular imports?"),
                    None,
                ));
            }
            let imported = self
                .load(&imp.uri, Some(&abspath), max_depth - 1)
                .map_err(|cause| failure(None, Some(cause)))?;
            imports.push(typed::Import {
                pos: imp.pos,
                uri: imp.uri.clone(),
                namespace: imp.namespace.clone(),
                aliases: imp.aliases.clone(),
                doc: imported,
            });
        }
        let checked = match check_document(&doc, &imports, self.options.check_quant) {
            Ok(checked) => checked,
            Err(errors) => return Err(invalid(source, errors)),
        };
        // a workflow's digest covers those of the tasks it calls
        let digest_source = Source::new(&source, &doc.comments, doc.declared_version.as_deref());
        for task in &checked.tasks {
            let _ = task.digest.set(task_digest(&digest_source, task));
        }
        if let Some(wf) = &checked.workflow {
            let _ = wf.digest.set(workflow_digest(&digest_source, wf));
        }
        Ok(Rc::new(typed::Document {
            uri: uri.to_string(),
            abspath,
            source,
            pos: doc.pos,
            version: doc.version,
            declared_version: doc.declared_version,
            imports,
            struct_typedefs: checked.struct_typedefs,
            tasks: checked.tasks,
            workflow: checked.workflow,
            comments: doc.comments,
        }))
    }

    /// The document's text and absolute path (the `miniwdl` command line's
    /// `read_source`).
    fn read_source(
        &mut self,
        uri: &str,
        importer: Option<&str>,
    ) -> Result<(String, String), LoadError> {
        if http::is_url(uri) {
            let bytes = http::download(uri).map_err(LoadError::Download)?;
            let source = py::decode_text(&bytes).map_err(LoadError::Other)?;
            return Ok((source, uri.to_string()));
        }
        if let Some(importer) = importer.filter(|i| http::is_url(i)) {
            // relative to the downloaded document's URL
            if uri.starts_with('/') {
                return Err(LoadError::Other(
                    "absolute import from downloaded WDL".to_string(),
                ));
            }
            let url = py::urljoin(importer, uri);
            if !http::is_url(&url) {
                // (miniwdl recurses until it crashes)
                return Err(LoadError::Other(format!(
                    "can't import {url} from downloaded WDL"
                )));
            }
            return self.read_source(&url, Some(importer));
        }
        let abspath = resolve_file_import(uri, &self.options.path, importer)?;
        let bytes =
            std::fs::read(&abspath).map_err(|e| LoadError::Other(py::os_error(&e, &abspath)))?;
        let source = py::decode_text(&bytes).map_err(LoadError::Other)?;
        if self.options.no_outside_imports {
            let dir = dirname(&abspath).to_string();
            let top_dir = self.top_dir.get_or_insert_with(|| dir.clone());
            let allowed = std::iter::once(top_dir as &String)
                .chain(&self.options.path)
                .any(|p| path_really_within(&abspath, p));
            if !allowed {
                return Err(LoadError::Other(format!(
                    "denied import from outside main WDL file's directory; strike \
                     --no-outside-imports or add to --path: {dir}"
                )));
            }
        }
        Ok((source, abspath))
    }
}

/// Find the file for a URI (miniwdl's `resolve_file_import`). A relative URI is
/// looked up in the importing document's directory (the working directory for
/// the main document), then in the `path` directories, last first.
pub fn resolve_file_import(
    uri: &str,
    path: &[String],
    importer: Option<&str>,
) -> Result<String, LoadError> {
    let uri = match uri.strip_prefix("file://") {
        Some(rest) if rest.starts_with('/') => rest,
        _ => uri,
    };
    let found = if uri.starts_with('/') {
        Some(abspath(uri))
    } else {
        let base = match importer {
            Some(importer) => dirname(importer).to_string(),
            None => py::getcwd(),
        };
        path.iter()
            .map(String::as_str)
            .chain(std::iter::once(base.as_str()))
            .rev()
            .map(|dir| abspath(&join(dir, uri)))
            .find(|f| is_file(f))
    };
    match found {
        Some(f) if is_file(&f) || f.starts_with("/dev/fd/") => Ok(f),
        _ => Err(LoadError::NotFound(uri.to_string())),
    }
}

fn is_file(path: &str) -> bool {
    std::fs::metadata(path).is_ok_and(|m| m.is_file())
}

/// The error message for a missing file, as Python's `FileNotFoundError` gives it.
pub fn not_found_message(uri: &str) -> String {
    format!("[Errno 2] No such file or directory: {}", py::repr(uri))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::Path;

    #[test]
    fn python_paths() {
        assert_eq!(py::normpath("/a/./b/../c//d/"), "/a/c/d");
        assert_eq!(py::normpath("//a/b"), "//a/b");
        assert_eq!(py::normpath("///a/b"), "/a/b");
        assert_eq!(py::normpath("/../a"), "/a");
        assert_eq!(py::normpath("../a/../../b"), "../../b");
        assert_eq!(py::normpath(""), ".");
        assert_eq!(dirname("/a/b.wdl"), "/a");
        assert_eq!(dirname("/b.wdl"), "/");
        assert_eq!(dirname("b.wdl"), "");
        assert_eq!(dirname("//x"), "//");
        assert_eq!(join("/a/", "b"), "/a/b");
        assert_eq!(join("", "b"), "b");
        assert_eq!(join("/a", "/b"), "/b");
        assert!(Path::new("/a/b").starts_with("/a"));
        assert!(!Path::new("/ab").starts_with("/a"));
    }

    #[test]
    fn python_messages() {
        assert_eq!(
            not_found_message("x.wdl"),
            "[Errno 2] No such file or directory: 'x.wdl'"
        );
        assert_eq!(py::repr("it's"), "\"it's\"");
        assert_eq!(
            py::decode_text(b"ab\xffc").unwrap_err(),
            "'utf-8' codec can't decode byte 0xff in position 2: invalid start byte"
        );
        assert_eq!(
            py::decode_text(b"\xe2\x28\xa1").unwrap_err(),
            "'utf-8' codec can't decode byte 0xe2 in position 0: invalid continuation byte"
        );
        assert_eq!(
            py::decode_text(b"a\xe2\x82").unwrap_err(),
            "'utf-8' codec can't decode bytes in position 1-2: unexpected end of data"
        );
    }
}
