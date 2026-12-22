//! `ugc-wdl input-template`: print a skeleton input JSON for a workflow's or
//! task's required inputs, as `miniwdl input-template` does; or, with
//! `--describe` (which miniwdl doesn't have), what a program would otherwise
//! load the document with miniwdl's Python package to learn: every input the
//! workflow or task takes, those of its calls included, and its outputs.

use std::process::ExitCode;

use ugc_wdl_lang::LoadOptions;
use ugc_wdl_lang::ast::MetaValue;
use ugc_wdl_lang::json::Json;
use ugc_wdl_lang::typed::{Call, Callee, WorkflowNode};
use ugc_wdl_lang::types::{Kind, Type};

use crate::check::Report;
use crate::cli::InputTemplateArgs;
use crate::run::{Exe, die, runner_exe};

pub fn input_template(args: &InputTemplateArgs) -> ExitCode {
    let Some(uri) = &args.uri else {
        // miniwdl fails with a Python exception
        eprintln!("AttributeError: 'NoneType' object has no attribute 'startswith'");
        return ExitCode::from(1);
    };
    let options = LoadOptions {
        path: args
            .language
            .path
            .iter()
            .map(|p| p.to_string_lossy().into_owned())
            .collect(),
        check_quant: !args.language.no_quant_check,
        no_outside_imports: args.language.no_outside_imports,
        ..LoadOptions::default()
    };
    let doc = match ugc_wdl_lang::load(uri, &options) {
        Ok(doc) => doc,
        Err(e) => {
            let mut report = Report::default();
            let status = report.top_level(&e, options.check_quant, false);
            eprint!("{}", report.text);
            return ExitCode::from(status);
        }
    };
    let exe = match runner_exe(&doc, args.task.as_deref()) {
        Ok(exe) => exe,
        Err(e) => die(&e.message),
    };
    let namespace = match exe {
        Exe::Workflow(w) if !args.no_namespace => format!("{}.", w.name),
        _ => String::new(),
    };
    if args.describe {
        println!("{}", description(exe, &namespace).dumps(Some(2)));
        return ExitCode::SUCCESS;
    }
    // TODO (as in miniwdl): opt in to optional inputs
    let template = exe
        .interface()
        .required_inputs
        .iter()
        .map(|(name, decl)| (format!("{namespace}{name}"), template_value(&decl.ty)))
        .collect();
    println!("{}", Json::Object(template).dumps(Some(2)));
    ExitCode::SUCCESS
}

/// The workflow or task for a program to read: its inputs as miniwdl's
/// `available_inputs` has them (so with `call.input` for each input a call
/// leaves for the caller, at any depth, and the `_runtime` of a WDL 1.1
/// task), each with its type, whether it has to be given, its default as the
/// expression is written, and what the `parameter_meta` of the task or
/// workflow that declares it says of it; and its outputs.
fn description(exe: Exe, namespace: &str) -> Json {
    let text = |s: &str| Json::Str(s.to_string());
    let interface = exe.interface();
    let inputs = interface
        .available_inputs
        .iter()
        .map(|(name, decl)| {
            let required = interface.required_inputs.iter().any(|(r, _)| r == name);
            Json::Object(vec![
                ("name".into(), text(&format!("{namespace}{name}"))),
                ("type".into(), text(&decl.ty.to_string())),
                ("required".into(), Json::Bool(required)),
                (
                    "default".into(),
                    decl.default
                        .as_ref()
                        .map_or(Json::Null, |e| text(&e.to_string())),
                ),
                (
                    "parameter_meta".into(),
                    parameter_meta(exe, name).map_or(Json::Null, MetaValue::to_json),
                ),
            ])
        })
        .collect();
    let outputs = interface
        .outputs
        .iter()
        .map(|(name, ty)| {
            Json::Object(vec![
                ("name".into(), text(&format!("{namespace}{name}"))),
                ("type".into(), text(&ty.to_string())),
            ])
        })
        .collect();
    let kind = match exe {
        Exe::Task(_) => "task",
        Exe::Workflow(_) => "workflow",
    };
    Json::Object(vec![
        ("name".into(), text(exe.name())),
        ("kind".into(), text(kind)),
        ("inputs".into(), Json::Array(inputs)),
        ("outputs".into(), Json::Array(outputs)),
    ])
}

/// The `parameter_meta` entry for an input: of the workflow or task itself,
/// or for `call.input` of the one the call (and the call in that, and so on)
/// is to.
fn parameter_meta<'a>(exe: Exe<'a>, name: &str) -> Option<&'a MetaValue> {
    let (calls, input) = match name.rsplit_once('.') {
        Some((calls, input)) => (calls.split('.').collect(), input),
        None => (Vec::new(), name),
    };
    let (mut meta, mut body) = match exe {
        Exe::Task(t) => (&t.parameter_meta, None),
        Exe::Workflow(w) => (&w.parameter_meta, Some(&w.body)),
    };
    for call in calls {
        (meta, body) = match &find_call(body?, call)?.callee {
            Callee::Task(t) => (&t.parameter_meta, None),
            Callee::Workflow(w) => (&w.parameter_meta, Some(&w.body)),
        };
    }
    meta.iter().find(|(k, _)| k == input).map(|(_, v)| v)
}

/// The call of that name in a workflow's body, in whatever scatter or
/// conditional sections.
fn find_call<'a>(body: &'a [WorkflowNode], name: &str) -> Option<&'a Call> {
    body.iter().find_map(|node| match node {
        WorkflowNode::Call(call) => (call.name == name).then_some(call),
        WorkflowNode::Scatter(s) => find_call(&s.body, name),
        WorkflowNode::Conditional(c) => find_call(&c.body, name),
        WorkflowNode::Decl(_) => None,
    })
}

/// A placeholder value for the type (miniwdl's `_type_to_input_template`).
fn template_value(ty: &Type) -> Json {
    match &ty.kind {
        Kind::Struct { def, .. } => Json::Object(
            def.members
                .iter()
                .filter(|(_, t)| !t.optional)
                .map(|(name, t)| (name.clone(), template_value(t)))
                .collect(),
        ),
        Kind::Array { item, .. } => Json::Array(vec![template_value(item)]),
        Kind::Map { key, value, .. } => {
            Json::Object(vec![(key.to_string(), template_value(value))])
        }
        Kind::Pair { left, right } => Json::Object(vec![
            ("left".into(), template_value(left)),
            ("right".into(), template_value(right)),
        ]),
        Kind::Int => Json::Int(42),
        // (miniwdl's example value, not π)
        #[allow(clippy::approx_constant)]
        Kind::Float => Json::Float(3.14),
        Kind::Boolean => Json::Bool(false),
        _ => Json::Str(ty.to_string()),
    }
}
