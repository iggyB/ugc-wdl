//! Errors reported while loading WDL, mirroring miniwdl's `WDL.Error` classes.

use std::fmt;

use crate::types::Type;

/// A source span. Lines and columns are 1-based and count characters; the end is
/// exclusive, as in miniwdl (which takes them from Lark).
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Default)]
pub struct Pos {
    pub line: u32,
    pub column: u32,
    pub end_line: u32,
    pub end_column: u32,
}

impl fmt::Display for Pos {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "({}:{})", self.line, self.column)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ErrorKind {
    /// `WDL.Error.SyntaxError`, including bad escapes and keywords used as names.
    Syntax,
    /// `WDL.Error.ValidationError`
    Validation,
    MultipleDefinitions,
    InvalidType,
    IndeterminateType,
    NoSuchTask,
    NoSuchCall,
    NoSuchFunction,
    WrongArity,
    NotAnArray,
    NoSuchMember,
    StaticTypeMismatch,
    IncompatibleOperand,
    UnknownIdentifier,
    NoSuchInput,
    UncallableWorkflow,
    StrayInputDeclaration,
    CircularDependencies,
    /// `WDL.Error.OutOfBounds`, an evaluation error miniwdl raises while type
    /// checking `[][i]`. It isn't a validation error, so it aborts loading.
    OutOfBounds,
    /// Input miniwdl fails on with an internal error (such as a failed assertion)
    /// instead of reporting a problem with the document.
    Internal,
}

impl ErrorKind {
    pub fn name(self) -> &'static str {
        match self {
            ErrorKind::Syntax => "SyntaxError",
            ErrorKind::Validation => "ValidationError",
            ErrorKind::MultipleDefinitions => "MultipleDefinitions",
            ErrorKind::InvalidType => "InvalidType",
            ErrorKind::IndeterminateType => "IndeterminateType",
            ErrorKind::NoSuchTask => "NoSuchTask",
            ErrorKind::NoSuchCall => "NoSuchCall",
            ErrorKind::NoSuchFunction => "NoSuchFunction",
            ErrorKind::WrongArity => "WrongArity",
            ErrorKind::NotAnArray => "NotAnArray",
            ErrorKind::NoSuchMember => "NoSuchMember",
            ErrorKind::StaticTypeMismatch => "StaticTypeMismatch",
            ErrorKind::IncompatibleOperand => "IncompatibleOperand",
            ErrorKind::UnknownIdentifier => "UnknownIdentifier",
            ErrorKind::NoSuchInput => "NoSuchInput",
            ErrorKind::UncallableWorkflow => "UncallableWorkflow",
            ErrorKind::StrayInputDeclaration => "StrayInputDeclaration",
            ErrorKind::CircularDependencies => "CircularDependencies",
            ErrorKind::OutOfBounds => "OutOfBounds",
            ErrorKind::Internal => "InternalError",
        }
    }

    /// Errors that abort loading outright rather than being collected with others
    /// (miniwdl raises them as exceptions other than `ValidationError`).
    pub fn is_fatal(self) -> bool {
        matches!(self, ErrorKind::OutOfBounds | ErrorKind::Internal)
    }
}

/// The types involved in a `StaticTypeMismatch`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Mismatch {
    pub expected: Type,
    pub actual: Type,
    /// Extra explanation, possibly empty.
    pub note: String,
}

impl Mismatch {
    /// miniwdl's `StaticTypeMismatch.__str__`.
    pub fn message(&self) -> String {
        let mut msg = format!("Expected {} instead of {}", self.expected, self.actual);
        let expected = self.expected.to_string();
        if !self.note.is_empty() {
            msg += "; ";
            msg += &self.note;
        } else if matches!(self.expected.kind, crate::types::Kind::Int)
            && matches!(self.actual.kind, crate::types::Kind::Float)
        {
            msg += "; perhaps try floor() or round()";
        } else if self.actual.to_string().replace('?', "") == expected {
            msg += " -- to coerce T? X into T, try select_first([X,defaultValue]) or select_first([X]) \
                    (which might fail at runtime); to coerce Array[T?] X into Array[T], try select_all(X)";
        }
        msg
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Error {
    pub kind: ErrorKind,
    pub pos: Pos,
    pub message: String,
    /// For `StaticTypeMismatch`, the types (`message` is rendered from them).
    pub mismatch: Option<Box<Mismatch>>,
}

impl Error {
    pub fn new(kind: ErrorKind, pos: Pos, message: impl Into<String>) -> Error {
        Error {
            kind,
            pos,
            message: message.into(),
            mismatch: None,
        }
    }

    /// A `StaticTypeMismatch` of `actual` where `expected` is required.
    pub fn mismatch(pos: Pos, expected: &Type, actual: &Type, note: impl Into<String>) -> Error {
        let mismatch = Mismatch {
            expected: expected.clone(),
            actual: actual.clone(),
            note: note.into(),
        };
        Error {
            kind: ErrorKind::StaticTypeMismatch,
            pos,
            message: mismatch.message(),
            mismatch: Some(Box::new(mismatch)),
        }
    }
}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{} {}: {}", self.pos, self.kind.name(), self.message)
    }
}

impl std::error::Error for Error {}

/// One or more errors from the same document, as miniwdl reports them: several are
/// sorted by position (miniwdl's `MultipleValidationErrors`).
pub type Errors = Vec<Error>;

/// miniwdl's `Error.multi_context()`: runs several checks, collecting the errors
/// of each instead of stopping at the first.
#[derive(Default)]
pub(crate) struct Multi {
    errors: Errors,
}

impl Multi {
    pub fn new() -> Multi {
        Multi::default()
    }

    /// The result's value, or `None` after recording its errors.
    pub fn try1<T>(&mut self, result: Result<T, Errors>) -> Option<T> {
        match result {
            Ok(v) => Some(v),
            Err(errors) => {
                self.errors.extend(errors);
                None
            }
        }
    }

    pub fn append(&mut self, error: Error) {
        self.errors.push(error);
    }

    pub fn is_empty(&self) -> bool {
        self.errors.is_empty()
    }

    /// The recorded errors, if any (miniwdl's `maybe_raise`).
    pub fn finish(self) -> Result<(), Errors> {
        let mut errors = self.errors;
        if errors.is_empty() {
            return Ok(());
        }
        errors.sort_by_key(|e| e.pos);
        Err(errors)
    }
}
