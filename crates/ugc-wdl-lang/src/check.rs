//! Type checking of documents, tasks and workflows, ported from miniwdl's
//! `WDL.Tree` (`Document.typecheck`, `Task.typecheck`, `Workflow.typecheck` and
//! their helpers). Which errors are reported together, which stop checking, and
//! their messages and positions follow miniwdl 1.15.

use std::collections::{HashMap, HashSet};
use std::rc::Rc;

use crate::ast;
use crate::error::{Error, ErrorKind, Errors, Multi};
use crate::infer::{ExprChecker, Ref, StructTypes, TypeEnv};
use crate::typed::{self, Callee, InputDecl, Interface, Referee};
use crate::types::{Kind, StructDef, Type, UNRESOLVED_STRUCT};
use crate::{Pos, Version};

type Result<T> = std::result::Result<T, Errors>;

fn err<T>(kind: ErrorKind, pos: Pos, message: impl Into<String>) -> Result<T> {
    Err(vec![Error::new(kind, pos, message)])
}

/// The type-checked parts of a document.
pub(crate) struct Checked {
    pub struct_typedefs: Vec<typed::StructTypeDef>,
    pub tasks: Vec<Rc<typed::Task>>,
    pub workflow: Option<Rc<typed::Workflow>>,
}

/// Type-check a parsed document whose imports have been loaded (miniwdl's
/// `Document.typecheck`).
pub(crate) fn check_document(
    doc: &ast::Document,
    imports: &[typed::Import],
    check_quant: bool,
) -> Result<Checked> {
    let ck = ExprChecker::new(doc.version, check_quant);
    let mut checker = DocChecker {
        doc,
        imports,
        ck: &ck,
        typedefs: Vec::new(),
        struct_types: StructTypes::new(),
    };
    let result = checker.check();
    // an error miniwdl doesn't collect stops it where it occurs
    if let Some(fatal) = ck.fatal.take() {
        return Err(vec![fatal]);
    }
    result
}

struct DocChecker<'a> {
    doc: &'a ast::Document,
    imports: &'a [typed::Import],
    ck: &'a ExprChecker,
    /// Struct types available in the document, most recently bound first.
    typedefs: Vec<typed::StructTypeDef>,
    struct_types: StructTypes,
}

/// Where a struct type available in a document is defined.
#[derive(Clone)]
enum StructSource {
    /// The document's own `struct` at this index.
    Local(usize),
    Imported(Rc<StructDef>),
}

struct Typedef {
    name: String,
    pos: Pos,
    source: StructSource,
    /// The import it came through, if imported.
    import: Option<usize>,
}

enum StructProblem {
    Unknown(String),
    Circular,
}

impl<'a> DocChecker<'a> {
    fn check(&mut self) -> Result<Checked> {
        self.setup_structs()?;
        let mut names = HashSet::new();
        let mut errors = Multi::new();
        let mut tasks = Vec::new();
        for task in &self.doc.tasks {
            if !names.insert(task.name.as_str()) {
                errors.append(Error::new(
                    ErrorKind::MultipleDefinitions,
                    task.pos,
                    format!("Multiple tasks named {}", task.name),
                ));
            }
            if let Some(t) = errors.try1(self.check_task(task)) {
                tasks.push(Rc::new(t));
            }
        }
        errors.finish()?;
        let mut workflow = None;
        if let Some(wf) = &self.doc.workflow {
            if names.contains(wf.name.as_str()) {
                return err(
                    ErrorKind::MultipleDefinitions,
                    wf.pos,
                    format!("Workflow name collides with a task also named {}", wf.name),
                );
            }
            workflow = Some(Rc::new(WorkflowChecker::new(self, wf, &tasks).check()?));
        }
        Ok(Checked {
            struct_typedefs: std::mem::take(&mut self.typedefs),
            tasks,
            workflow,
        })
    }

    // ---- struct types (Document.typecheck, _import_structs,
    // _initialize_struct_typedefs) ----

    fn setup_structs(&mut self) -> Result<()> {
        let doc = self.doc;
        let mut namespaces = HashSet::new();
        for imp in self.imports {
            if !namespaces.insert(imp.namespace.as_str()) {
                return err(
                    ErrorKind::MultipleDefinitions,
                    doc.pos,
                    format!("Multiple imports with namespace {}", imp.namespace),
                );
            }
        }

        // struct types in the order they're bound, oldest first
        let mut typedefs: Vec<Typedef> = doc
            .structs
            .iter()
            .enumerate()
            .map(|(i, s)| Typedef {
                name: s.name.clone(),
                pos: s.pos,
                source: StructSource::Local(i),
                import: None,
            })
            .collect();
        let find = |typedefs: &[Typedef], name: &str| typedefs.iter().position(|t| t.name == name);
        let kind_of = |t: &Typedef| match t.import {
            Some(_) => "type/alias from another imported",
            None => "type in this",
        };
        for (k, imp) in self.imports.iter().enumerate() {
            let mut imported: Vec<(String, Rc<StructDef>)> = imp
                .doc
                .struct_typedefs
                .iter()
                .map(|t| (t.name.clone(), t.def.clone()))
                .collect();
            for (name, alias) in &imp.aliases {
                let Some(i) = imported.iter().position(|(n, _)| n == name) else {
                    return err(
                        ErrorKind::NoSuchMember,
                        imp.pos,
                        format!("No such member '{name}'"),
                    );
                };
                if imported.iter().any(|(n, _)| n == alias) {
                    return err(
                        ErrorKind::MultipleDefinitions,
                        imp.pos,
                        format!(
                            "struct type alias {alias} collides with another struct type in the imported document"
                        ),
                    );
                }
                if let Some(c) = find(&typedefs, alias) {
                    return err(
                        ErrorKind::MultipleDefinitions,
                        imp.pos,
                        format!(
                            "struct type alias {alias} collides with a struct {} document",
                            kind_of(&typedefs[c])
                        ),
                    );
                }
                if alias != name {
                    let (_, def) = imported.remove(i);
                    imported.push((alias.clone(), def));
                }
            }
            for (name, def) in imported {
                match find(&typedefs, &name) {
                    Some(e) => {
                        let existing = &typedefs[e];
                        let existing_id = match &existing.source {
                            StructSource::Imported(d) => d.type_id(),
                            StructSource::Local(i) => local_type_id(&doc.structs[*i], imp.pos)?,
                        };
                        if existing_id != def.type_id() {
                            return err(
                                ErrorKind::MultipleDefinitions,
                                imp.pos,
                                format!(
                                    "imported struct {name} must be aliased because it collides with a struct {} document",
                                    kind_of(existing)
                                ),
                            );
                        }
                    }
                    None => typedefs.push(Typedef {
                        name,
                        pos: imp.pos,
                        source: StructSource::Imported(def),
                        import: Some(k),
                    }),
                }
            }
        }

        // check the document's own struct types for unknown member types and cycles
        let lookup: HashMap<&str, StructSource> = typedefs
            .iter()
            .map(|t| (t.name.as_str(), t.source.clone()))
            .collect();
        let mut validated = vec![false; doc.structs.len()];
        for t in typedefs.iter().rev() {
            let StructSource::Local(i) = t.source else {
                continue;
            };
            for (_, member_ty) in &doc.structs[i].members {
                if let Err(problem) = self.walk_struct_type(member_ty, &[], &lookup, &mut validated)
                {
                    return match problem {
                        StructProblem::Unknown(name) => err(
                            ErrorKind::InvalidType,
                            t.pos,
                            format!("Unknown type {name}"),
                        ),
                        StructProblem::Circular => err(
                            ErrorKind::CircularDependencies,
                            t.pos,
                            "circular dependencies",
                        ),
                    };
                }
            }
            validated[i] = true;
        }

        // now build the definitions
        let mut built: Vec<Option<Rc<StructDef>>> = vec![None; doc.structs.len()];
        for t in typedefs.iter().rev() {
            let def = match &t.source {
                StructSource::Local(i) => self.build_struct(*i, &lookup, &mut built),
                StructSource::Imported(d) => d.clone(),
            };
            self.typedefs.push(typed::StructTypeDef {
                pos: t.pos,
                name: t.name.clone(),
                def,
                import: t.import,
            });
        }
        let mut struct_types = StructTypes::new();
        for t in &self.typedefs {
            struct_types = struct_types.bind(t.name.clone(), t.def.clone());
        }
        self.struct_types = struct_types;
        Ok(())
    }

    /// miniwdl's `_resolve_struct_types` on a struct member type: every struct
    /// type it refers to (transitively) must exist, and none may contain itself.
    fn walk_struct_type(
        &self,
        ty: &ast::Type,
        path: &[usize],
        lookup: &HashMap<&str, StructSource>,
        validated: &mut [bool],
    ) -> std::result::Result<(), StructProblem> {
        match &ty.kind {
            ast::TypeKind::StructInstance(name) => {
                let source = lookup
                    .get(name.as_str())
                    .ok_or_else(|| StructProblem::Unknown(name.clone()))?;
                let StructSource::Local(j) = *source else {
                    // imported types were checked in their own document
                    return Ok(());
                };
                if path.contains(&j) {
                    return Err(StructProblem::Circular);
                }
                if validated[j] {
                    return Ok(());
                }
                let mut path2 = vec![j];
                path2.extend_from_slice(path);
                for (_, member_ty) in &self.doc.structs[j].members {
                    self.walk_struct_type(member_ty, &path2, lookup, validated)?;
                }
                Ok(())
            }
            ast::TypeKind::Array { item, .. } => {
                self.walk_struct_type(item, path, lookup, validated)
            }
            ast::TypeKind::Map { key, value } => {
                self.walk_struct_type(key, path, lookup, validated)?;
                self.walk_struct_type(value, path, lookup, validated)
            }
            ast::TypeKind::Pair { left, right } => {
                self.walk_struct_type(left, path, lookup, validated)?;
                self.walk_struct_type(right, path, lookup, validated)
            }
            _ => Ok(()),
        }
    }

    fn build_struct(
        &self,
        i: usize,
        lookup: &HashMap<&str, StructSource>,
        built: &mut Vec<Option<Rc<StructDef>>>,
    ) -> Rc<StructDef> {
        if let Some(def) = &built[i] {
            return def.clone();
        }
        let members = self.doc.structs[i]
            .members
            .iter()
            .map(|(name, ty)| (name.clone(), self.build_type(ty, lookup, built)))
            .collect();
        let def = Rc::new(StructDef {
            members,
            unresolved: false,
        });
        built[i] = Some(def.clone());
        def
    }

    fn build_type(
        &self,
        ty: &ast::Type,
        lookup: &HashMap<&str, StructSource>,
        built: &mut Vec<Option<Rc<StructDef>>>,
    ) -> Type {
        let kind = match &ty.kind {
            ast::TypeKind::StructInstance(name) => {
                let def = match &lookup[name.as_str()] {
                    StructSource::Local(j) => self.build_struct(*j, lookup, built),
                    StructSource::Imported(d) => d.clone(),
                };
                Kind::Struct {
                    name: name.clone(),
                    def,
                }
            }
            ast::TypeKind::Array { item, nonempty } => Kind::Array {
                item: Box::new(self.build_type(item, lookup, built)),
                nonempty: *nonempty,
            },
            ast::TypeKind::Map { key, value } => Kind::Map {
                key: Box::new(self.build_type(key, lookup, built)),
                value: Box::new(self.build_type(value, lookup, built)),
                literal_keys: None,
            },
            ast::TypeKind::Pair { left, right } => Kind::Pair {
                left: Box::new(self.build_type(left, lookup, built)),
                right: Box::new(self.build_type(right, lookup, built)),
            },
            ast::TypeKind::Int => Kind::Int,
            ast::TypeKind::Float => Kind::Float,
            ast::TypeKind::Boolean => Kind::Boolean,
            ast::TypeKind::String => Kind::String,
            ast::TypeKind::File => Kind::File,
            ast::TypeKind::Directory => Kind::Directory,
        };
        Type {
            kind,
            optional: ty.optional,
        }
    }

    /// The type of a declaration, with struct types resolved (miniwdl's
    /// `_resolve_struct_types`).
    fn resolve_type(&self, pos: Pos, ty: &ast::Type) -> Result<Type> {
        let r = |t: &ast::Type| self.resolve_type(pos, t).map(Box::new);
        let kind = match &ty.kind {
            ast::TypeKind::StructInstance(name) => match self.struct_types.resolve(name) {
                Some(def) => Kind::Struct {
                    name: name.clone(),
                    def: def.clone(),
                },
                None => return err(ErrorKind::InvalidType, pos, format!("Unknown type {name}")),
            },
            ast::TypeKind::Array { item, nonempty } => Kind::Array {
                item: r(item)?,
                nonempty: *nonempty,
            },
            ast::TypeKind::Map { key, value } => Kind::Map {
                key: r(key)?,
                value: r(value)?,
                literal_keys: None,
            },
            ast::TypeKind::Pair { left, right } => Kind::Pair {
                left: r(left)?,
                right: r(right)?,
            },
            ast::TypeKind::Int => Kind::Int,
            ast::TypeKind::Float => Kind::Float,
            ast::TypeKind::Boolean => Kind::Boolean,
            ast::TypeKind::String => Kind::String,
            ast::TypeKind::File => Kind::File,
            ast::TypeKind::Directory => Kind::Directory,
        };
        Ok(Type {
            kind,
            optional: ty.optional,
        })
    }

    // ---- declarations ----

    /// Bind a declaration in `env` (miniwdl's `Decl.add_to_type_env`), returning
    /// the new environment and the declaration's resolved type.
    fn add_decl(
        &self,
        d: &ast::Decl,
        env: &TypeEnv,
        id: usize,
        collision_ok: bool,
    ) -> Result<(TypeEnv, Type)> {
        if !collision_ok {
            if env.has_binding(&d.name) {
                return err(
                    ErrorKind::MultipleDefinitions,
                    d.pos,
                    format!("Multiple declarations of {}", d.name),
                );
            }
            if env.has_namespace(&d.name) {
                return err(
                    ErrorKind::MultipleDefinitions,
                    d.pos,
                    format!("Value/call name collision on {}", d.name),
                );
            }
        }
        let ty = self.resolve_type(d.pos, &d.ty)?;
        let r = Ref {
            node: id,
            referee: Referee {
                id,
                pos: d.pos,
                call: false,
            },
        };
        let env = match ty.kind {
            Kind::Struct { .. } => add_struct_instance(&d.name, &ty, env, Some(r)),
            _ => env.bind(d.name.clone(), (ty.clone(), Some(r))),
        };
        Ok((env, ty))
    }

    /// Type-check a declaration's expression against its type
    /// (miniwdl's `Decl.typecheck`).
    fn typecheck_expr(&self, expr: &ast::Expr, ty: &Type, env: &TypeEnv) -> Result<typed::Expr> {
        let e = self.ck.infer(expr, env, Some(&self.struct_types))?;
        self.ck.typecheck(&e, ty).map_err(|e| vec![e])?;
        Ok(e)
    }

    // ---- tasks (Task.typecheck) ----

    fn check_task(&self, task: &ast::Task) -> Result<typed::Task> {
        let ck = self.ck;
        let structs = Some(&self.struct_types);
        if task.inputs.is_some() {
            for d in &task.postinputs {
                if !d.ty.optional && d.expr.is_none() {
                    return err(
                        ErrorKind::StrayInputDeclaration,
                        task.pos,
                        format!(
                            "unbound non-optional declaration {} {} outside task input{{}} section",
                            type_str(&d.ty),
                            d.name
                        ),
                    );
                }
            }
        }
        let inputs = task.inputs.as_deref().unwrap_or_default();
        let decls: Vec<&ast::Decl> = inputs
            .iter()
            .chain(&task.postinputs)
            .chain(&task.outputs)
            .collect();
        let n_in = inputs.len() + task.postinputs.len();

        // bind inputs & postinputs first, allowing forward references
        let mut env = TypeEnv::new();
        let mut types: Vec<Option<Type>> = vec![None; decls.len()];
        for (i, d) in decls[..n_in].iter().enumerate() {
            let (env2, ty) = self.add_decl(d, &env, i, false)?;
            env = env2;
            types[i] = Some(ty);
        }

        let mut errors = Multi::new();
        let mut exprs: Vec<Option<typed::Expr>> = vec![None; decls.len()];
        let mut deps: Vec<Vec<usize>> = vec![vec![]; decls.len()];
        for (i, d) in decls[..n_in].iter().enumerate() {
            if let Some(expr) = &d.expr {
                ck.take_referees();
                let ty = types[i].as_ref().unwrap();
                if let Some(e) = errors.try1(self.typecheck_expr(expr, ty, &env)) {
                    exprs[i] = Some(e);
                    deps[i] = ck.take_referees();
                }
            }
        }
        let mut runtime = Vec::new();
        for (key, expr) in &task.runtime {
            if let Some(e) = errors.try1(ck.infer(expr, &env, structs)) {
                runtime.push((key.clone(), e));
            }
        }
        // WDL 1.2 exposes the task's runtime info as `task` in the command and
        // outputs (not to declarations or runtime expressions)
        let (command_env, mut output_env) = match self.doc.version >= Version::V1_2 {
            true => {
                let task_env = |output_section| {
                    let ty =
                        task_runtime_info_type(&task.meta, &task.parameter_meta, output_section);
                    add_struct_instance("task", &ty, &env, None)
                };
                let command_env = task_env(false);
                (command_env, task_env(true))
            }
            false => (env.clone(), env.clone()),
        };
        let command = errors.try1(ck.string_parts(&task.command.parts, &command_env, structs));
        let available = match &task.inputs {
            Some(inputs) => 0..inputs.len(),
            None => 0..task.postinputs.len(),
        };
        let available_offset = if task.inputs.is_some() {
            0
        } else {
            inputs.len()
        };
        for i in available.clone() {
            let i = i + available_offset;
            let ty = types[i].as_ref().unwrap();
            errors.try1(check_map_keys(ty, &decls[i].name, decls[i].pos));
        }
        for (i, d) in decls.iter().enumerate().skip(n_in) {
            if let Some((env2, ty)) = errors.try1(self.add_decl(d, &output_env, i, false)) {
                output_env = env2;
                types[i] = Some(ty);
            }
        }
        if !errors.is_empty() {
            return Err(errors.finish().unwrap_err());
        }
        ck.task_outputs.set(true);
        for (i, d) in decls.iter().enumerate().skip(n_in) {
            let ty = types[i].as_ref().unwrap();
            ck.take_referees();
            let expr = d.expr.as_ref().expect("task outputs are bound");
            if let Some(e) = errors.try1(self.typecheck_expr(expr, ty, &output_env)) {
                exprs[i] = Some(e);
                deps[i] = ck.take_referees();
            }
            errors.try1(check_map_keys(ty, &d.name, d.pos));
        }
        ck.task_outputs.set(false);
        errors.finish()?;

        // circular dependencies among declarations
        let order: Vec<usize> = (0..decls.len()).collect();
        if let Some(i) = first_in_cycle(&order, decls.len(), |i| deps[i].clone()) {
            return err(
                ErrorKind::CircularDependencies,
                decls[i].pos,
                "circular dependencies",
            );
        }

        let mut out: Vec<typed::Decl> = decls
            .iter()
            .enumerate()
            .map(|(i, d)| typed::Decl {
                id: i,
                pos: d.pos,
                ty: types[i].take().unwrap(),
                name: d.name.clone(),
                expr: exprs[i].take(),
                env: d.env,
            })
            .collect();
        let outputs = out.split_off(n_in);
        let postinputs = out.split_off(inputs.len());
        let inputs = task.inputs.as_ref().map(|_| out);

        let mut interface = Interface::default();
        let available_decls = inputs.as_ref().unwrap_or(&postinputs);
        for d in available_decls {
            interface.available_inputs.push((
                d.name.clone(),
                InputDecl {
                    pos: d.pos,
                    ty: d.ty.clone(),
                    default: decls[d.id].expr.clone(),
                },
            ));
        }
        if self.doc.version >= Version::V1_1 {
            // placeholders exposing runtime overrides
            let names: &[&str] = match self.doc.version >= Version::V1_2 {
                true => &["_requirements", "_runtime"],
                false => &["_runtime"],
            };
            for name in names {
                interface.available_inputs.push((
                    name.to_string(),
                    InputDecl {
                        pos: task.pos,
                        ty: Type::any(),
                        default: None,
                    },
                ));
            }
        }
        interface.required_inputs = interface
            .available_inputs
            .iter()
            .filter(|(n, d)| d.default.is_none() && !d.ty.optional && !n.starts_with('_'))
            .cloned()
            .collect();
        interface.outputs = outputs
            .iter()
            .map(|d| (d.name.clone(), d.ty.clone()))
            .collect();

        Ok(typed::Task {
            pos: task.pos,
            name: task.name.clone(),
            inputs,
            postinputs,
            command: typed::Command {
                pos: task.command.pos,
                heredoc: task.command.heredoc,
                parts: command.expect("command checked"),
            },
            outputs,
            parameter_meta: task.parameter_meta.clone(),
            runtime,
            meta: task.meta.clone(),
            runtime_section: task.runtime_section.clone(),
            interface,
            digest: Default::default(),
        })
    }

    /// Re-report a lone `StaticTypeMismatch` involving an imported struct type by
    /// the name the struct goes by in this document
    /// (miniwdl's `_translate_struct_mismatch`).
    fn translate_struct_mismatch<T>(&self, result: Result<T>) -> Result<T> {
        match result {
            Err(mut errors)
                if errors.len() == 1 && errors[0].kind == ErrorKind::StaticTypeMismatch =>
            {
                let e = &errors[0];
                let m = e.mismatch.as_ref().expect("mismatch details");
                let rename = |t: &Type| -> Type {
                    let Kind::Struct { def, .. } = &t.kind else {
                        return t.clone();
                    };
                    let mut t = t.clone();
                    for td in &self.typedefs {
                        if Rc::ptr_eq(&td.def, def) {
                            t = Type {
                                kind: Kind::Struct {
                                    name: td.name.clone(),
                                    def: td.def.clone(),
                                },
                                optional: t.optional,
                            };
                        }
                    }
                    t
                };
                let e2 = Error::mismatch(
                    e.pos,
                    &rename(&m.expected),
                    &rename(&m.actual),
                    m.note.clone(),
                );
                errors[0] = e2;
                Err(errors)
            }
            other => other,
        }
    }
}

/// miniwdl's `_add_struct_instance_to_type_env`: bind a struct-typed value and,
/// recursively, each of its members as `name.member`.
fn add_struct_instance(name: &str, ty: &Type, env: &TypeEnv, r: Option<Ref>) -> TypeEnv {
    let mut ans = env.bind(name.to_string(), (ty.clone(), r));
    let Kind::Struct { def, .. } = &ty.kind else {
        unreachable!("a struct type")
    };
    for (member, member_ty) in &def.members {
        let member_name = format!("{name}.{member}");
        ans = match member_ty.kind {
            Kind::Struct { .. } => add_struct_instance(&member_name, member_ty, &ans, r),
            _ => ans.bind(member_name, (member_ty.clone(), r)),
        };
    }
    ans
}

/// The type of a WDL 1.2 task's runtime info `task` (miniwdl's
/// `Task.task_runtime_info_struct_type`), for a task with these `meta` and
/// `parameter_meta` sections, with `return_code` in the output section. Each call
/// names the struct types of `meta` and `parameter_meta` afresh.
pub fn task_runtime_info_type(
    meta: &ast::Meta,
    parameter_meta: &ast::Meta,
    output_section: bool,
) -> Type {
    let meta = meta_type(&ast::MetaValue::Object(meta.clone()), "__task_meta");
    let parameter_meta = meta_type(
        &ast::MetaValue::Object(parameter_meta.clone()),
        "__task_parameter_meta",
    );
    let opt = |t: Type| t.with_optional(true);
    let mut members = vec![
        ("name", Type::string()),
        ("id", Type::string()),
        ("container", opt(Type::string())),
        ("cpu", Type::float()),
        ("memory", Type::int()),
        ("gpu", Type::array(Type::string())),
        ("fpga", Type::array(Type::string())),
        ("disks", Type::map(Type::string(), Type::int())),
        ("attempt", Type::int()),
        ("end_time", opt(Type::int())),
        ("meta", meta),
        ("parameter_meta", parameter_meta),
    ];
    if output_section {
        members.push(("return_code", Type::int()));
    }
    Type::new(Kind::Struct {
        name: "__task".to_string(),
        def: Rc::new(StructDef {
            members: members
                .into_iter()
                .map(|(k, t)| (k.to_string(), t))
                .collect(),
            unresolved: false,
        }),
    })
}

/// The type miniwdl infers for a meta value (`Value._infer_from_json` with
/// `struct_types`): objects become struct types with fresh names, and arrays
/// `Array[Any]`.
fn meta_type(v: &ast::MetaValue, prefix: &str) -> Type {
    use ast::MetaValue as M;
    match v {
        M::Null => Type::none(),
        M::Boolean(_) => Type::boolean(),
        M::Int(_) => Type::int(),
        M::Float(_) => Type::float(),
        M::String(_) => Type::string(),
        M::Array(items) => {
            for item in items {
                meta_type(item, prefix); // (numbering any objects in it)
            }
            Type::array(Type::any())
        }
        M::Object(members) => {
            let members = members
                .iter()
                .map(|(k, v)| (k.clone(), meta_type(v, prefix)))
                .collect();
            Type::new(Kind::Struct {
                name: format!("{prefix}_{}", crate::types::fresh_struct_id()),
                def: Rc::new(StructDef {
                    members,
                    unresolved: false,
                }),
            })
        }
    }
}

/// Map keys of inputs and outputs must convert to and from JSON strings
/// (miniwdl's `_check_serializable_map_keys`).
fn check_map_keys(t: &Type, name: &str, pos: Pos) -> Result<()> {
    if let Kind::Map { key, .. } = &t.kind
        && (!key.coerces(&Type::string(), true) || !Type::string().coerces(key, true))
    {
        return err(
            ErrorKind::Validation,
            pos,
            format!(
                "{t} may not be used in input/output {name} because the keys cannot be written to/from JSON"
            ),
        );
    }
    for p in t.parameters() {
        check_map_keys(&p, name, pos)?;
    }
    Ok(())
}

/// miniwdl's type id of one of the document's own struct types, taken before its
/// members are resolved; miniwdl fails an assertion if a member is a struct.
fn local_type_id(s: &ast::StructTypeDef, pos: Pos) -> Result<String> {
    let mut members: Vec<&(String, ast::Type)> = s.members.iter().collect();
    members.sort_by(|a, b| a.0.cmp(&b.0));
    let mut parts = Vec::new();
    for (name, ty) in members {
        if matches!(ty.kind, ast::TypeKind::StructInstance(_)) {
            return err(
                ErrorKind::Internal,
                pos,
                format!(
                    "AssertionError: struct {} member {name} is unresolved",
                    s.name
                ),
            );
        }
        parts.push(format!("{name} : {}", type_str(ty)));
    }
    Ok(format!("struct({})", parts.join(", ")))
}

/// A type as written, e.g. `Array[Foo]+?`.
pub(crate) fn type_str(ty: &ast::Type) -> String {
    let base = match &ty.kind {
        ast::TypeKind::Int => "Int".to_string(),
        ast::TypeKind::Float => "Float".to_string(),
        ast::TypeKind::Boolean => "Boolean".to_string(),
        ast::TypeKind::String => "String".to_string(),
        ast::TypeKind::File => "File".to_string(),
        ast::TypeKind::Directory => "Directory".to_string(),
        ast::TypeKind::StructInstance(name) => name.clone(),
        ast::TypeKind::Array { item, nonempty } => {
            format!(
                "Array[{}]{}",
                type_str(item),
                if *nonempty { "+" } else { "" }
            )
        }
        ast::TypeKind::Map { key, value } => format!("Map[{},{}]", type_str(key), type_str(value)),
        ast::TypeKind::Pair { left, right } => {
            format!("Pair[{},{}]", type_str(left), type_str(right))
        }
    };
    if ty.optional { base + "?" } else { base }
}

/// The first node in `order` that is part of or depends on a dependency cycle
/// (what miniwdl's `_detect_cycles` reports). `deps(i)` lists what node `i`
/// depends on.
fn first_in_cycle(order: &[usize], n: usize, deps: impl Fn(usize) -> Vec<usize>) -> Option<usize> {
    let mut dependents: Vec<Vec<usize>> = vec![vec![]; n];
    let mut indegree = vec![0usize; n];
    let mut present = vec![false; n];
    for &i in order {
        present[i] = true;
    }
    for &i in order {
        let mut ds = deps(i);
        ds.sort_unstable();
        ds.dedup();
        for d in ds {
            if present[d] {
                dependents[d].push(i);
                indegree[i] += 1;
            }
        }
    }
    let mut ready: Vec<usize> = order
        .iter()
        .copied()
        .filter(|&i| indegree[i] == 0)
        .collect();
    let mut removed = vec![false; n];
    while let Some(i) = ready.pop() {
        removed[i] = true;
        for &j in &dependents[i] {
            indegree[j] -= 1;
            if indegree[j] == 0 {
                ready.push(j);
            }
        }
    }
    order.iter().copied().find(|&i| !removed[i])
}

// ---- workflows (Workflow.typecheck and helpers) ----

/// A node of the workflow being checked. Sections gather their body's values for
/// the rest of the workflow through `Gather` nodes, as in miniwdl.
struct Node<'a> {
    pos: Pos,
    kind: NodeKind<'a>,
    /// Declarations: the resolved type.
    ty: Option<Type>,
    /// Calls: the resolved callee.
    callee: Option<Callee>,
    /// Scatters & conditionals: the expression, once checked.
    expr: Option<typed::Expr>,
    /// Declarations: the checked expression.
    decl_expr: Option<typed::Expr>,
    /// Calls: the checked inputs.
    inputs: Vec<(String, typed::Expr)>,
    /// Sections: the environment inside the section.
    env: Option<TypeEnv>,
    deps: Vec<usize>,
}

enum NodeKind<'a> {
    Decl(&'a ast::Decl),
    Call(&'a ast::Call),
    Scatter(&'a ast::Scatter, Section),
    Conditional(&'a ast::Conditional, Section),
    /// Values of the referee (a body node or a nested gather) seen from outside
    /// the enclosing section.
    Gather(usize),
}

#[derive(Clone)]
struct Section {
    body: Vec<usize>,
    /// (referee, gather node) for each value the section exposes.
    gathers: Vec<(usize, usize)>,
}

struct WorkflowChecker<'d, 'a> {
    doc: &'d DocChecker<'a>,
    wf: &'a ast::Workflow,
    tasks: &'d [Rc<typed::Task>],
    nodes: Vec<Node<'a>>,
    inputs: Vec<usize>,
    body: Vec<usize>,
    outputs: Vec<usize>,
    env: Option<TypeEnv>,
}

fn call_name(c: &ast::Call) -> &str {
    c.alias
        .as_deref()
        .unwrap_or_else(|| c.callee.last().unwrap())
}

impl<'d, 'a> WorkflowChecker<'d, 'a> {
    fn new(doc: &'d DocChecker<'a>, wf: &'a ast::Workflow, tasks: &'d [Rc<typed::Task>]) -> Self {
        let mut c = WorkflowChecker {
            doc,
            wf,
            tasks,
            nodes: Vec::new(),
            inputs: Vec::new(),
            body: Vec::new(),
            outputs: Vec::new(),
            env: None,
        };
        for d in wf.inputs.iter().flatten() {
            let i = c.push(d.pos, NodeKind::Decl(d));
            c.inputs.push(i);
        }
        for n in &wf.body {
            let i = c.add(n);
            c.body.push(i);
        }
        for d in wf.outputs.iter().flatten() {
            let i = c.push(d.pos, NodeKind::Decl(d));
            c.outputs.push(i);
        }
        c
    }

    fn push(&mut self, pos: Pos, kind: NodeKind<'a>) -> usize {
        self.nodes.push(Node {
            pos,
            kind,
            ty: None,
            callee: None,
            expr: None,
            decl_expr: None,
            inputs: Vec::new(),
            env: None,
            deps: Vec::new(),
        });
        self.nodes.len() - 1
    }

    fn add(&mut self, n: &'a ast::WorkflowNode) -> usize {
        match n {
            ast::WorkflowNode::Decl(d) => self.push(d.pos, NodeKind::Decl(d)),
            ast::WorkflowNode::Call(c) => self.push(c.pos, NodeKind::Call(c)),
            ast::WorkflowNode::Scatter(s) => {
                let section = self.section(&s.body);
                self.push(s.pos, NodeKind::Scatter(s, section))
            }
            ast::WorkflowNode::Conditional(c) => {
                let section = self.section(&c.body);
                self.push(c.pos, NodeKind::Conditional(c, section))
            }
        }
    }

    fn section(&mut self, body: &'a [ast::WorkflowNode]) -> Section {
        let body: Vec<usize> = body.iter().map(|n| self.add(n)).collect();
        let mut gathers = Vec::new();
        for &elt in &body {
            let referees = match self.section_of(elt) {
                Some(s) => s.gathers.iter().map(|&(_, g)| g).collect(),
                None => vec![elt],
            };
            for r in referees {
                let g = self.push(self.nodes[r].pos, NodeKind::Gather(r));
                gathers.push((r, g));
            }
        }
        Section { body, gathers }
    }

    fn section_of(&self, i: usize) -> Option<&Section> {
        match &self.nodes[i].kind {
            NodeKind::Scatter(_, s) | NodeKind::Conditional(_, s) => Some(s),
            _ => None,
        }
    }

    fn body_of(&self, section: Option<usize>) -> Vec<usize> {
        match section {
            None => self.body.clone(),
            Some(s) => self.section_of(s).unwrap().body.clone(),
        }
    }

    /// Calls in the workflow, including those within sections.
    fn calls(&self, body: &[usize], out: &mut Vec<usize>) {
        for &i in body {
            match &self.nodes[i].kind {
                NodeKind::Call(_) => out.push(i),
                NodeKind::Scatter(_, s) | NodeKind::Conditional(_, s) => self.calls(&s.body, out),
                _ => {}
            }
        }
    }

    fn check(mut self) -> Result<typed::Workflow> {
        let ck = self.doc.ck;
        let mut calls = Vec::new();
        self.calls(&self.body.clone(), &mut calls);

        // 1. resolve calls
        let mut errors = Multi::new();
        for &c in &calls {
            if let Some(callee) = errors.try1(self.resolve_call(c)) {
                self.nodes[c].callee = Some(callee);
            }
        }
        errors.finish()?;

        // 2. type environments of the workflow and each section
        self.build_env(None, TypeEnv::new())?;

        // 3. type-check declarations and call inputs
        let wf_env = self.env.clone().unwrap();
        let mut complete_calls = true;
        let mut errors = Multi::new();
        for &i in &self.inputs.clone() {
            let NodeKind::Decl(d) = self.nodes[i].kind else {
                unreachable!()
            };
            if let Some(expr) = &d.expr {
                ck.take_referees();
                let ty = self.nodes[i].ty.clone().unwrap();
                if let Some(e) = errors.try1(self.doc.typecheck_expr(expr, &ty, &wf_env)) {
                    self.nodes[i].decl_expr = Some(e);
                    self.nodes[i].deps = ck.take_referees();
                }
            }
        }
        if errors.try1(self.typecheck_body(None)) == Some(false) {
            complete_calls = false;
        }
        for i in self.own_inputs() {
            let ty = self.nodes[i].ty.clone().unwrap();
            let NodeKind::Decl(d) = self.nodes[i].kind else {
                unreachable!()
            };
            errors.try1(check_map_keys(&ty, &d.name, d.pos));
        }
        if !self.outputs.is_empty() {
            let mut names = HashSet::new();
            let mut output_env = wf_env.clone();
            for &i in &self.outputs.clone() {
                let NodeKind::Decl(d) = self.nodes[i].kind else {
                    unreachable!()
                };
                if !names.insert(d.name.as_str()) {
                    errors.append(Error::new(
                        ErrorKind::MultipleDefinitions,
                        d.pos,
                        format!("multiple workflow outputs named {}", d.name),
                    ));
                }
                // not collected: this discards the errors so far, as in miniwdl
                let (env2, ty) = self.doc.add_decl(d, &output_env, i, false)?;
                ck.take_referees();
                let expr = d.expr.as_ref().expect("workflow outputs are bound");
                if let Some(e) = errors.try1(self.doc.typecheck_expr(expr, &ty, &output_env)) {
                    self.nodes[i].decl_expr = Some(e);
                    self.nodes[i].deps = ck.take_referees();
                }
                output_env = env2;
                errors.try1(check_map_keys(&ty, &d.name, d.pos));
                self.nodes[i].ty = Some(ty);
            }
        }
        errors.finish()?;

        // 4. circular dependencies
        let mut order = Vec::new();
        for &i in self.inputs.iter().chain(&self.body).chain(&self.outputs) {
            self.visit_order(i, &mut order);
        }
        let deps = |i: usize| -> Vec<usize> {
            let mut ds = self.nodes[i].deps.clone();
            if let NodeKind::Gather(r) = self.nodes[i].kind {
                ds.push(r);
            }
            ds
        };
        // body nodes also depend on their section
        let mut section_of: HashMap<usize, usize> = HashMap::new();
        for (s, node) in self.nodes.iter().enumerate() {
            if let NodeKind::Scatter(_, sec) | NodeKind::Conditional(_, sec) = &node.kind {
                for &ch in sec.body.iter().chain(sec.gathers.iter().map(|(_, g)| g)) {
                    section_of.insert(ch, s);
                }
            }
        }
        let all_deps = |i: usize| {
            let mut ds = deps(i);
            if let Some(&s) = section_of.get(&i) {
                ds.push(s);
            }
            ds
        };
        if let Some(i) = first_in_cycle(&order, self.nodes.len(), all_deps) {
            return err(
                ErrorKind::CircularDependencies,
                self.nodes[i].pos,
                "circular dependencies",
            );
        }

        Ok(self.finish(complete_calls, &calls))
    }

    fn visit_order(&self, i: usize, order: &mut Vec<usize>) {
        order.push(i);
        if let Some(s) = self.section_of(i) {
            for &ch in s.body.iter().chain(s.gathers.iter().map(|(_, g)| g)) {
                self.visit_order(ch, order);
            }
        }
    }

    /// The workflow's own input declarations: the input section, or else the
    /// declarations at the top level of the body.
    fn own_inputs(&self) -> Vec<usize> {
        match self.wf.inputs {
            Some(_) => self.inputs.clone(),
            None => self
                .body
                .iter()
                .copied()
                .filter(|&i| matches!(self.nodes[i].kind, NodeKind::Decl(_)))
                .collect(),
        }
    }

    /// miniwdl's `Call.resolve`.
    fn resolve_call(&self, i: usize) -> Result<Callee> {
        let NodeKind::Call(c) = self.nodes[i].kind else {
            unreachable!()
        };
        let id = &c.callee;
        let full = id.join(".");
        let target = id.last().unwrap();
        let mut callee = None;
        // tasks & workflow of the called document
        let (tasks, workflow, this_doc): (&[Rc<typed::Task>], Option<&Rc<typed::Workflow>>, bool) =
            match id.len() {
                1 => (self.tasks, None, true),
                2 => match self.doc.imports.iter().rfind(|imp| imp.namespace == id[0]) {
                    Some(imp) => (&imp.doc.tasks, imp.doc.workflow.as_ref(), false),
                    None => (&[], None, false),
                },
                _ => (&[], None, false),
            };
        let workflow_name = match this_doc {
            true => Some(self.wf.name.as_str()),
            false => workflow.map(|w| w.name.as_str()),
        };
        if workflow_name == Some(target.as_str()) {
            if this_doc {
                return err(
                    ErrorKind::CircularDependencies,
                    c.pos,
                    "circular dependencies",
                );
            }
            let wf = workflow.unwrap();
            if !wf.complete_calls || (wf.outputs.is_none() && !wf.interface.outputs.is_empty()) {
                return err(
                    ErrorKind::UncallableWorkflow,
                    c.pos,
                    format!(
                        "Cannot call subworkflow {full} because its own calls have missing required inputs, and/or it lacks an output section"
                    ),
                );
            }
            callee = Some(Callee::Workflow(wf.clone()));
        } else if let Some(t) = tasks.iter().rfind(|t| &t.name == target) {
            callee = Some(Callee::Task(t.clone()));
        }
        let Some(callee) = callee else {
            return err(
                ErrorKind::NoSuchTask,
                c.pos,
                format!("No such task/workflow: {full}"),
            );
        };
        if call_name(c) == self.wf.name {
            return err(
                ErrorKind::MultipleDefinitions,
                c.pos,
                "Call's name may not equal the containing workflow's",
            );
        }
        Ok(callee)
    }

    /// Bind what a workflow node makes visible after it (miniwdl's
    /// `add_to_type_env` for each node type).
    fn add_to_env(&mut self, i: usize, env: &TypeEnv) -> Result<TypeEnv> {
        match &self.nodes[i].kind {
            NodeKind::Decl(d) => {
                let (env2, ty) = self.doc.add_decl(d, env, i, false)?;
                self.nodes[i].ty = Some(ty);
                Ok(env2)
            }
            NodeKind::Call(c) => {
                let callee = self.nodes[i].callee.clone().expect("resolved call");
                let name = call_name(c);
                if env.has_binding(name) {
                    return err(
                        ErrorKind::MultipleDefinitions,
                        c.pos,
                        format!("Value/call name collision on {name}"),
                    );
                }
                if env.has_namespace(name) {
                    return err(
                        ErrorKind::MultipleDefinitions,
                        c.pos,
                        format!(
                            "Workflow has multiple calls named {name}; give calls distinct names using `call {} as NAME ...`",
                            callee.name()
                        ),
                    );
                }
                let r = Some(Ref {
                    node: i,
                    referee: Referee {
                        id: i,
                        pos: c.pos,
                        call: true,
                    },
                });
                let mut outputs = TypeEnv::new();
                for (o, t) in callee.interface().outputs.iter().rev() {
                    outputs = outputs.bind(format!("{name}.{o}"), (t.clone(), r));
                }
                Ok(outputs.merge(&env.bind(format!("{name}._present"), (Type::any(), r))))
            }
            NodeKind::Scatter(_, section) | NodeKind::Conditional(_, section) => {
                let section = section.clone();
                let scatter = matches!(self.nodes[i].kind, NodeKind::Scatter(..));
                let mut inner = TypeEnv::new();
                for &elt in &section.body {
                    inner = self.add_to_env(elt, &inner)?;
                }
                // values from a statically nonempty scatter are nonempty arrays
                let nonempty = self.nodes[i].expr.as_ref().is_some_and(|e| e.ty.nonempty());
                let gathered = inner.map(|name, (ty, r)| {
                    let r = r.expect("section values have referees");
                    let g = section
                        .gathers
                        .iter()
                        .find(|(referee, _)| *referee == r.node)
                        .map(|(_, g)| *g)
                        .expect("gather node");
                    let ty = match scatter {
                        true => Type::array_of(ty.clone(), nonempty),
                        false => ty.with_optional(true),
                    };
                    let r = Ref {
                        node: g,
                        referee: r.referee,
                    };
                    Some((name.to_string(), (ty, Some(r))))
                });
                Ok(gathered.merge(env))
            }
            NodeKind::Gather(_) => unreachable!("gathers aren't in section bodies"),
        }
    }

    /// miniwdl's `_build_workflow_type_env`: the environment inside the workflow
    /// and each section, checking scatter and conditional expressions on the way.
    fn build_env(&mut self, section: Option<usize>, outer: TypeEnv) -> Result<()> {
        let doc = self.doc;
        let ck = doc.ck;
        let structs = Some(&doc.struct_types);
        let mut env = outer;
        match section {
            None => {
                for i in self.inputs.clone() {
                    env = self.add_to_env(i, &env)?;
                }
            }
            Some(s) => match self.nodes[s].kind {
                NodeKind::Scatter(sc, _) => {
                    ck.take_referees();
                    let e = ck.infer(&sc.expr, &env, structs)?;
                    self.nodes[s].deps = ck.take_referees();
                    let Some(item) = e.ty.item().cloned().filter(|_| e.ty.is_array()) else {
                        return err(ErrorKind::NotAnArray, sc.expr.pos, "Not an array");
                    };
                    self.nodes[s].expr = Some(e);
                    if item.is_any() {
                        return err(
                            ErrorKind::IndeterminateType,
                            sc.expr.pos,
                            "can't infer item type of empty array",
                        );
                    }
                    if env.has_binding(&sc.variable) {
                        return err(
                            ErrorKind::MultipleDefinitions,
                            sc.pos,
                            format!("Name collision for scatter variable {}", sc.variable),
                        );
                    }
                    if env.has_namespace(&sc.variable) {
                        return err(
                            ErrorKind::MultipleDefinitions,
                            sc.pos,
                            format!("Call name collision for scatter variable {}", sc.variable),
                        );
                    }
                    env = env.bind(sc.variable.clone(), (item, None));
                }
                NodeKind::Conditional(c, _) => {
                    ck.take_referees();
                    let e = ck.infer(&c.expr, &env, structs)?;
                    self.nodes[s].deps = ck.take_referees();
                    let ty = e.ty.clone();
                    self.nodes[s].expr = Some(e);
                    if !ty.coerces(&Type::boolean(), true) {
                        return Err(vec![Error::mismatch(c.expr.pos, &Type::boolean(), &ty, "")]);
                    }
                }
                _ => unreachable!("a section"),
            },
        }

        let body = self.body_of(section);
        let section_pos = match section {
            None => self.wf.pos,
            Some(s) => self.nodes[s].pos,
        };
        for &child in &body {
            if self.section_of(child).is_some() {
                // the child sees its siblings (but not itself) from outside
                let mut child_outer = env.clone();
                for &sibling in &body {
                    if sibling != child {
                        child_outer = self.add_to_env(sibling, &child_outer)?;
                    }
                }
                self.build_env(Some(child), child_outer)?;
            } else if let NodeKind::Decl(d) = self.nodes[child].kind
                && !d.ty.optional
                && d.expr.is_none()
            {
                if self.wf.inputs.is_some() {
                    return err(
                        ErrorKind::StrayInputDeclaration,
                        section_pos,
                        format!(
                            "unbound non-optional declaration {} {} outside workflow input{{}} section",
                            type_str(&d.ty),
                            d.name
                        ),
                    );
                } else if section.is_some() {
                    return err(
                        ErrorKind::StrayInputDeclaration,
                        section_pos,
                        format!(
                            "unbound non-optional declaration {} {} inside scatter/conditional section",
                            type_str(&d.ty),
                            d.name
                        ),
                    );
                }
            }
        }
        for &child in &body {
            env = self.add_to_env(child, &env)?;
        }
        match section {
            None => self.env = Some(env),
            Some(s) => self.nodes[s].env = Some(env),
        }
        Ok(())
    }

    /// miniwdl's `_typecheck_workflow_body`: returns whether all calls supply
    /// their required inputs.
    fn typecheck_body(&mut self, section: Option<usize>) -> Result<bool> {
        let doc = self.doc;
        let ck = doc.ck;
        let env = match section {
            None => self.env.clone(),
            Some(s) => self.nodes[s].env.clone(),
        }
        .expect("environment built");
        let mut complete = true;
        let mut errors = Multi::new();
        for child in self.body_of(section) {
            match self.nodes[child].kind {
                NodeKind::Decl(d) => {
                    if let Some(expr) = &d.expr {
                        ck.take_referees();
                        let ty = self.nodes[child].ty.clone().unwrap();
                        let r = doc.translate_struct_mismatch(doc.typecheck_expr(expr, &ty, &env));
                        if let Some(e) = errors.try1(r) {
                            self.nodes[child].decl_expr = Some(e);
                            self.nodes[child].deps = ck.take_referees();
                        }
                    }
                }
                NodeKind::Call(_) => {
                    let r = self.typecheck_call(child, &env);
                    if errors.try1(doc.translate_struct_mismatch(r)) == Some(false) {
                        complete = false;
                    }
                }
                NodeKind::Scatter(..) | NodeKind::Conditional(..) => {
                    let r = self.typecheck_body(Some(child));
                    if errors.try1(doc.translate_struct_mismatch(r)) == Some(false) {
                        complete = false;
                    }
                }
                NodeKind::Gather(_) => unreachable!(),
            }
        }
        errors.finish()?;
        Ok(complete)
    }

    /// miniwdl's `Call.typecheck_input`: returns whether the call supplies all
    /// the callee's required inputs.
    fn typecheck_call(&mut self, i: usize, env: &TypeEnv) -> Result<bool> {
        let doc = self.doc;
        let ck = doc.ck;
        let NodeKind::Call(c) = self.nodes[i].kind else {
            unreachable!()
        };
        let callee = self.nodes[i].callee.clone().unwrap();
        let mut deps = Vec::new();
        for after in &c.after {
            match env.resolve(&format!("{after}._present")) {
                Some((_, Some(r))) => deps.push(r.node),
                _ => {
                    return err(
                        ErrorKind::NoSuchCall,
                        c.pos,
                        format!("No such call in this workflow: {after}"),
                    );
                }
            }
        }
        let iface = callee.interface();
        let mut required: Vec<&str> = iface
            .required_inputs
            .iter()
            .map(|(n, _)| n.as_str())
            .collect();
        let mut errors = Multi::new();
        let mut inputs = Vec::new();
        for (name, expr) in &c.inputs {
            let no_such_input = || {
                Error::new(
                    ErrorKind::NoSuchInput,
                    expr.pos,
                    format!("No such input {name}"),
                )
            };
            match iface.input(name) {
                None => errors.append(no_such_input()),
                Some(decl) => {
                    // an input with a default may be given None
                    let ty = match decl.default.is_some() {
                        true => decl.ty.with_optional(true),
                        false => decl.ty.clone(),
                    };
                    match &expr.kind {
                        // miniwdl reports `input: x` with no x in scope this way
                        ast::ExprKind::Ident(n) if !env.has_binding(n) => {
                            errors.append(no_such_input())
                        }
                        _ => {
                            ck.take_referees();
                            if let Some(e) = errors.try1(doc.typecheck_expr(expr, &ty, env)) {
                                inputs.push((name.clone(), e));
                                deps.extend(ck.take_referees());
                            }
                        }
                    }
                }
            }
            required.retain(|r| r != name);
        }
        errors.finish()?;
        self.nodes[i].deps = deps;
        self.nodes[i].inputs = inputs;
        Ok(required.is_empty())
    }

    /// Outputs a node exposes when the workflow has no output section (miniwdl's
    /// `effective_outputs`).
    fn effective_outputs(&self, i: usize) -> Vec<(String, Type)> {
        match &self.nodes[i].kind {
            NodeKind::Call(c) => {
                let name = call_name(c);
                self.nodes[i]
                    .callee
                    .as_ref()
                    .unwrap()
                    .interface()
                    .outputs
                    .iter()
                    .map(|(o, t)| (format!("{name}.{o}"), t.clone()))
                    .collect()
            }
            NodeKind::Scatter(_, s) | NodeKind::Conditional(_, s) => {
                let scatter = matches!(self.nodes[i].kind, NodeKind::Scatter(..));
                let nonempty = self.nodes[i].expr.as_ref().is_some_and(|e| e.ty.nonempty());
                let mut inner = Vec::new();
                // later elements first, as miniwdl merges them
                for &elt in s.body.iter().rev() {
                    if !matches!(self.nodes[elt].kind, NodeKind::Decl(_)) {
                        inner.extend(self.effective_outputs(elt));
                    }
                }
                inner
                    .into_iter()
                    .map(|(n, t)| match scatter {
                        true => (n, Type::array_of(t, nonempty)),
                        false => (n, t.with_optional(true)),
                    })
                    .collect()
            }
            _ => vec![],
        }
    }

    fn decl(&mut self, i: usize) -> typed::Decl {
        let NodeKind::Decl(d) = self.nodes[i].kind else {
            unreachable!()
        };
        typed::Decl {
            id: i,
            pos: d.pos,
            ty: self.nodes[i].ty.clone().expect("resolved type"),
            name: d.name.clone(),
            expr: self.nodes[i].decl_expr.take(),
            env: d.env,
        }
    }

    fn typed_node(&mut self, i: usize) -> typed::WorkflowNode {
        match self.nodes[i].kind {
            NodeKind::Decl(_) => typed::WorkflowNode::Decl(self.decl(i)),
            NodeKind::Call(c) => typed::WorkflowNode::Call(typed::Call {
                id: i,
                pos: c.pos,
                callee_id: c.callee.clone(),
                name: call_name(c).to_string(),
                inputs: std::mem::take(&mut self.nodes[i].inputs),
                after: c.after.clone(),
                callee: self.nodes[i].callee.clone().unwrap(),
            }),
            NodeKind::Scatter(s, ref section) => {
                let body = section.body.clone();
                typed::WorkflowNode::Scatter(typed::Scatter {
                    pos: s.pos,
                    variable: s.variable.clone(),
                    expr: self.nodes[i].expr.take().unwrap(),
                    body: body.into_iter().map(|b| self.typed_node(b)).collect(),
                })
            }
            NodeKind::Conditional(c, ref section) => {
                let body = section.body.clone();
                typed::WorkflowNode::Conditional(typed::Conditional {
                    pos: c.pos,
                    expr: self.nodes[i].expr.take().unwrap(),
                    body: body.into_iter().map(|b| self.typed_node(b)).collect(),
                })
            }
            NodeKind::Gather(_) => unreachable!(),
        }
    }

    fn finish(mut self, complete_calls: bool, calls: &[usize]) -> typed::Workflow {
        let wf = self.wf;
        let mut interface = Interface::default();
        for i in self.own_inputs() {
            let NodeKind::Decl(d) = self.nodes[i].kind else {
                unreachable!()
            };
            interface.available_inputs.push((
                d.name.clone(),
                InputDecl {
                    pos: d.pos,
                    ty: self.nodes[i].ty.clone().unwrap(),
                    default: d.expr.clone(),
                },
            ));
        }
        interface.required_inputs = interface
            .available_inputs
            .iter()
            .filter(|(_, d)| d.default.is_none() && !d.ty.optional)
            .cloned()
            .collect();
        for &c in calls {
            let NodeKind::Call(call) = self.nodes[c].kind else {
                unreachable!()
            };
            let name = call_name(call);
            let supplied = |n: &str| call.inputs.iter().any(|(k, _)| k == n);
            let iface = self.nodes[c].callee.as_ref().unwrap().interface();
            for (n, d) in &iface.available_inputs {
                if !supplied(n) {
                    interface
                        .available_inputs
                        .push((format!("{name}.{n}"), d.clone()));
                }
            }
            for (n, d) in &iface.required_inputs {
                if !supplied(n) {
                    interface
                        .required_inputs
                        .push((format!("{name}.{n}"), d.clone()));
                }
            }
        }
        interface.outputs = match wf.outputs {
            Some(_) => self
                .outputs
                .iter()
                .map(|&i| {
                    let NodeKind::Decl(d) = self.nodes[i].kind else {
                        unreachable!()
                    };
                    (d.name.clone(), self.nodes[i].ty.clone().unwrap())
                })
                .collect(),
            None => self
                .body
                .iter()
                .flat_map(|&i| self.effective_outputs(i))
                .collect(),
        };

        let inputs = wf.inputs.as_ref().map(|_| {
            self.inputs
                .clone()
                .into_iter()
                .map(|i| self.decl(i))
                .collect()
        });
        let body = self
            .body
            .clone()
            .into_iter()
            .map(|i| self.typed_node(i))
            .collect();
        let outputs = wf.outputs.as_ref().map(|_| {
            self.outputs
                .clone()
                .into_iter()
                .map(|i| self.decl(i))
                .collect()
        });
        typed::Workflow {
            pos: wf.pos,
            name: wf.name.clone(),
            inputs,
            body,
            outputs,
            parameter_meta: wf.parameter_meta.clone(),
            meta: wf.meta.clone(),
            interface,
            complete_calls,
            digest: Default::default(),
        }
    }
}

/// Type-checks declarations and an expression outside any document, as
/// `miniwdl eval` does: no struct types are defined, and each declaration joins
/// the environment the next ones are checked in.
pub struct StandaloneChecker {
    ck: ExprChecker,
    env: TypeEnv,
    decls: usize,
}

impl StandaloneChecker {
    pub fn new(version: Version, check_quant: bool) -> StandaloneChecker {
        StandaloneChecker {
            ck: ExprChecker::new(version, check_quant),
            env: TypeEnv::new(),
            decls: 0,
        }
    }

    /// Check a declaration's expression against its type and add it to the
    /// environment (miniwdl's `Decl.typecheck` then `Decl.add_to_type_env`).
    pub fn decl(&mut self, d: &ast::Decl) -> Result<typed::Decl> {
        let expr = match &d.expr {
            Some(e) => {
                let e = self.checked(|ck, env| ck.infer(e, env, Some(&StructTypes::new())))?;
                // miniwdl checks against the struct type before finding it's unknown,
                // and fails with an assertion if that means looking at its members
                let ty = unresolved_type(&d.ty);
                if let Err(error) = self.ck.typecheck(&e, &ty) {
                    let unresolved = error
                        .mismatch
                        .as_ref()
                        .is_some_and(|m| m.note == UNRESOLVED_STRUCT);
                    if let (true, Some(name)) = (unresolved, struct_name(&d.ty)) {
                        return err(ErrorKind::Internal, d.pos, format!("Unknown type {name}"));
                    }
                    return Err(vec![error]);
                }
                Some(e)
            }
            None => None,
        };
        let id = self.decls;
        self.decls += 1;
        if self.env.has_binding(&d.name) {
            return err(
                ErrorKind::MultipleDefinitions,
                d.pos,
                format!("Multiple declarations of {}", d.name),
            );
        }
        if self.env.has_namespace(&d.name) {
            return err(
                ErrorKind::MultipleDefinitions,
                d.pos,
                format!("Value/call name collision on {}", d.name),
            );
        }
        if let Some(name) = struct_name(&d.ty) {
            return err(
                ErrorKind::InvalidType,
                d.pos,
                format!("Unknown type {name}"),
            );
        }
        let ty = unresolved_type(&d.ty);
        let referee = Referee {
            id,
            pos: d.pos,
            call: false,
        };
        let r = Ref { node: id, referee };
        self.env = self.env.bind(d.name.clone(), (ty.clone(), Some(r)));
        Ok(typed::Decl {
            id,
            pos: d.pos,
            ty,
            name: d.name.clone(),
            expr,
            env: d.env,
        })
    }

    /// Infer an expression's type in the environment of the declarations so far
    /// (miniwdl's `Expr.infer_type`).
    pub fn expr(&self, e: &ast::Expr) -> Result<typed::Expr> {
        self.checked(|ck, env| ck.infer(e, env, Some(&StructTypes::new())))
    }

    fn checked<T>(&self, f: impl FnOnce(&ExprChecker, &TypeEnv) -> Result<T>) -> Result<T> {
        let result = f(&self.ck, &self.env);
        // an error miniwdl doesn't collect stops it where it occurs
        if let Some(fatal) = self.ck.fatal.take() {
            return Err(vec![fatal]);
        }
        result
    }
}

/// The first struct type named in `ty`.
fn struct_name(ty: &ast::Type) -> Option<&str> {
    match &ty.kind {
        ast::TypeKind::StructInstance(name) => Some(name),
        ast::TypeKind::Array { item, .. } => struct_name(item),
        ast::TypeKind::Map { key, value } => struct_name(key).or_else(|| struct_name(value)),
        ast::TypeKind::Pair { left, right } => struct_name(left).or_else(|| struct_name(right)),
        _ => None,
    }
}

/// A declared type as it is before struct types are resolved: struct types have
/// no members.
fn unresolved_type(ty: &ast::Type) -> Type {
    let r = |t: &ast::Type| Box::new(unresolved_type(t));
    let kind = match &ty.kind {
        ast::TypeKind::StructInstance(name) => Kind::Struct {
            name: name.clone(),
            def: Rc::new(StructDef {
                members: vec![],
                unresolved: true,
            }),
        },
        ast::TypeKind::Array { item, nonempty } => Kind::Array {
            item: r(item),
            nonempty: *nonempty,
        },
        ast::TypeKind::Map { key, value } => Kind::Map {
            key: r(key),
            value: r(value),
            literal_keys: None,
        },
        ast::TypeKind::Pair { left, right } => Kind::Pair {
            left: r(left),
            right: r(right),
        },
        ast::TypeKind::Int => Kind::Int,
        ast::TypeKind::Float => Kind::Float,
        ast::TypeKind::Boolean => Kind::Boolean,
        ast::TypeKind::String => Kind::String,
        ast::TypeKind::File => Kind::File,
        ast::TypeKind::Directory => Kind::Directory,
    };
    Type {
        kind,
        optional: ty.optional,
    }
}
