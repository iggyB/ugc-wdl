//! Running a workflow (miniwdl's `WDL.runtime.workflow` and
//! `_workflow_state`): the state machine that evaluates the workflow's
//! expressions and says which calls to make, and the run directory, log and
//! outputs around it. Making the calls is up to the driver.

use std::cell::RefCell;
use std::collections::{BTreeSet, HashMap, HashSet};
use std::rc::Rc;

use ugc_wdl_lang::Version;
use ugc_wdl_lang::env::Bindings;
use ugc_wdl_lang::eval::{Env, Evaluator};
use ugc_wdl_lang::json::Json;
use ugc_wdl_lang::py;
use ugc_wdl_lang::typed::{Call, Callee, Document, Task, Workflow};
use ugc_wdl_lang::types::Type;
use ugc_wdl_lang::value::{Data, EvalErrorKind, Value};

use super::cache::{AddPaths, CallCache};
use super::error::{Class, Exe, RunError, SourcePos};
use super::fs::{at, lock_for_run, provision_run_dir, write_atomic};
use super::graph::{Graph, NodeKind};
use super::log::{LogFile, Logger, abbreviated};
use super::outputs::{link_outputs, warn_output_basename_collisions, warn_struct_extra};
use super::settings::Settings;
use super::stdlib::{
    WorkflowFiles, resolve_source_relative_paths, resolve_workflow_path, source_dir,
};
use super::task::Source;
use super::values::{
    fspaths, rewrite_env_paths, rewrite_value_paths, values_to_json, write_values_json,
};
use crate::msg;

/// The documents tasks and workflows come from, for error positions and the
/// WDL version to evaluate them in.
#[derive(Default)]
pub struct Sources {
    tasks: HashMap<*const Task, Source>,
    workflows: HashMap<*const Workflow, Source>,
}

impl Sources {
    pub fn new(doc: &Document) -> Sources {
        let mut s = Sources::default();
        s.add(doc);
        s
    }

    fn add(&mut self, doc: &Document) {
        let source = Source {
            uri: doc.uri.clone(),
            abspath: doc.abspath.clone(),
            version: doc.version,
        };
        for t in &doc.tasks {
            self.tasks.insert(Rc::as_ptr(t), source.clone());
        }
        if let Some(w) = &doc.workflow {
            self.workflows.insert(Rc::as_ptr(w), source.clone());
        }
        for imp in &doc.imports {
            self.add(&imp.doc);
        }
    }

    pub fn task(&self, t: &Task) -> Source {
        self.tasks[&(t as *const Task)].clone()
    }

    pub fn workflow(&self, w: &Workflow) -> Source {
        self.workflows[&(w as *const Workflow)].clone()
    }
}

/// A job: a graph node, for one element of each scatter around it.
#[derive(Debug, Clone)]
struct Job {
    node: usize,
    deps: BTreeSet<String>,
    /// Index text, variable and value of each scatter around the job,
    /// outermost first.
    scatter_stack: Vec<(String, String, Value)>,
}

/// A call for the driver to make (miniwdl's `CallInstructions`).
#[derive(Debug, Clone)]
pub struct CallInstructions<'w> {
    /// The job id, unique in the workflow, which names the call's run
    /// directory.
    pub id: String,
    pub call: &'w Call,
    pub inputs: Env,
}

impl CallInstructions<'_> {
    pub fn callee(&self) -> &Callee {
        &self.call.callee
    }
}

/// miniwdl's `StateMachine`.
pub struct StateMachine<'w> {
    logger: Logger,
    run_dir: String,
    workflow: &'w Workflow,
    source: Source,
    settings: Rc<Settings>,
    graph: Graph<'w>,
    inputs: Env,
    jobs: HashMap<String, Job>,
    job_outputs: HashMap<String, Env>,
    finished: HashSet<String>,
    running: HashSet<String>,
    waiting: HashSet<String>,
    /// For each waiting job, how many of its dependencies haven't finished.
    unmet: HashMap<String, usize>,
    /// The waiting jobs depending on each job.
    dependents: HashMap<String, Vec<String>>,
    /// Waiting jobs whose dependencies have all finished.
    ready: BTreeSet<String>,
    /// Paths supplied as inputs or made by the run (miniwdl's
    /// `fspath_allowlist`).
    pub allowlist: Rc<RefCell<BTreeSet<String>>>,
    /// The paths relative to the source that the workflow and its calls used,
    /// for the call cache.
    pub add_paths: Rc<RefCell<AddPaths>>,
    cache: Rc<CallCache>,
}

impl<'w> StateMachine<'w> {
    pub fn new(
        logger: Logger,
        run_dir: &str,
        workflow: &'w Workflow,
        source: Source,
        settings: Rc<Settings>,
        inputs: &Env,
        cache: Rc<CallCache>,
    ) -> StateMachine<'w> {
        // A None supplied for an input with a default and a type without `?`
        // gets the default.
        let inputs = inputs.filter(|name, v| {
            !(v.is_null()
                && workflow
                    .interface
                    .input(name)
                    .is_some_and(|d| d.default.is_some() && !d.ty.optional))
        });
        let mut sm = StateMachine {
            logger,
            run_dir: run_dir.to_string(),
            workflow,
            source,
            settings,
            graph: Graph::new(workflow),
            allowlist: Rc::new(RefCell::new(fspaths(&inputs))),
            add_paths: Rc::default(),
            inputs,
            jobs: HashMap::new(),
            job_outputs: HashMap::new(),
            finished: HashSet::new(),
            running: HashSet::new(),
            waiting: HashSet::new(),
            unmet: HashMap::new(),
            dependents: HashMap::new(),
            ready: BTreeSet::new(),
            cache,
        };
        for n in sm.graph.top.clone() {
            let node = &sm.graph.nodes[n];
            let mut deps = node.deps.clone();
            // an input's dependencies don't matter when it's supplied
            if let NodeKind::Decl { decl, .. } = node.kind
                && sm.inputs.has_binding(&decl.name)
            {
                deps.clear();
            }
            let id = node.id.clone();
            sm.schedule(
                id,
                Job {
                    node: n,
                    deps,
                    scatter_stack: Vec::new(),
                },
            );
        }
        sm
    }

    /// The outputs, once the workflow is done.
    pub fn outputs(&self) -> Option<&Env> {
        if self.finished.len() < self.jobs.len() {
            return None;
        }
        self.job_outputs.get("outputs")
    }

    fn schedule(&mut self, id: String, job: Job) {
        self.logger.debug(msg!(
            "schedule",
            node = id,
            dependencies = job.deps.iter().cloned().collect::<Vec<_>>()
        ));
        assert!(!self.jobs.contains_key(&id), "job {id} scheduled twice");
        let unmet = job
            .deps
            .iter()
            .filter(|d| !self.finished.contains(*d))
            .count();
        for d in &job.deps {
            if !self.finished.contains(d) {
                self.dependents
                    .entry(d.clone())
                    .or_default()
                    .push(id.clone());
            }
        }
        if unmet == 0 {
            self.ready.insert(id.clone());
        }
        self.unmet.insert(id.clone(), unmet);
        self.waiting.insert(id.clone());
        self.jobs.insert(id, job);
    }

    fn mark_finished(&mut self, id: &str, outputs: Env) {
        self.job_outputs.insert(id.to_string(), outputs);
        self.running.remove(id);
        self.finished.insert(id.to_string());
        for dependent in self.dependents.remove(id).unwrap_or_default() {
            if let Some(k) = self.unmet.get_mut(&dependent) {
                *k -= 1;
                if *k == 0 {
                    self.ready.insert(dependent);
                }
            }
        }
    }

    /// Advance the workflow, returning the next call to make, if any (miniwdl's
    /// `StateMachine.step`). Call it until it returns `None`, initially and
    /// after each [`StateMachine::call_finished`].
    pub fn step(&mut self) -> Result<Option<CallInstructions<'w>>, RunError> {
        let mut runnable: Vec<String> = Vec::new();
        loop {
            if runnable.is_empty() {
                runnable = self.ready.iter().rev().cloned().collect();
            }
            let Some(job_id) = runnable.pop() else {
                if self.running.is_empty() && !self.waiting.is_empty() {
                    let mut missing: BTreeSet<&String> = BTreeSet::new();
                    for j in &self.waiting {
                        missing.extend(
                            self.jobs[j]
                                .deps
                                .iter()
                                .filter(|d| !self.finished.contains(*d)),
                        );
                    }
                    return Err(RunError::new(
                        Class::Other("AssertionError"),
                        format!("deadlocked: {missing:?}"),
                    ));
                }
                return Ok(None);
            };
            self.ready.remove(&job_id);
            self.waiting.remove(&job_id);
            self.unmet.remove(&job_id);
            self.running.insert(job_id.clone());

            match self.do_job(&job_id) {
                Err(e) => return Err(e.with_job(&job_id)),
                Ok(Done::Call(c)) => return Ok(Some(c)),
                Ok(Done::Values(env)) => {
                    self.logger.info(msg!(
                        "visit",
                        node = job_id,
                        values = abbreviated(env_json(&env))
                    ));
                    self.mark_finished(&job_id, env);
                }
            }
        }
    }

    /// Record a call's outputs (miniwdl's `StateMachine.call_finished`).
    pub fn call_finished(&mut self, job_id: &str, outputs: &Env) {
        assert!(self.running.contains(job_id));
        self.logger.notice(msg!("finish", job = job_id));
        self.logger.info(msg!(
            "output",
            job = job_id,
            values = abbreviated(env_json(outputs))
        ));
        let job = &self.jobs[job_id];
        let NodeKind::Call(call) = self.graph.nodes[job.node].kind else {
            panic!("{job_id} isn't a call");
        };
        self.allowlist.borrow_mut().extend(fspaths(outputs));
        let wrapped = outputs.wrap_namespace(&call.name);
        self.mark_finished(job_id, wrapped);
    }

    fn doc_pos(&self) -> SourcePos {
        self.source.pos(self.workflow.pos)
    }

    fn do_job(&mut self, job_id: &str) -> Result<Done<'w>, RunError> {
        let job = self.jobs[job_id].clone();
        let node = self.graph.nodes[job.node].clone();
        if let NodeKind::Gather {
            section,
            final_referee,
            ..
        } = node.kind
        {
            return Ok(Done::Values(self.gather(section, final_referee, &job.deps)));
        }

        // the environment: the scatter variables, then the dependencies' values
        let mut scatter_vars: Env = Bindings::new();
        for (_, name, v) in &job.scatter_stack {
            scatter_vars = scatter_vars.bind(name.clone(), v.clone());
        }
        let mut deps_env: Env = Bindings::new();
        for d in job.deps.iter().rev() {
            deps_env = self.job_outputs[d].merge(&deps_env);
        }
        let env = scatter_vars.merge(&deps_env);
        self.logger.debug(msg!(
            "env",
            node = job_id,
            values = abbreviated(env_json(&env))
        ));

        let settings = self.settings.clone();
        let allowlist = self.allowlist.clone();
        let run_dir = self.run_dir.clone();
        let cache = self.cache.clone();
        let add_paths = self.add_paths.clone();
        let abspath = self.source.abspath.clone();
        let files = WorkflowFiles {
            settings: &settings,
            allowlist: &allowlist,
            run_dir: &run_dir,
            cache: &cache,
            version: self.source.version,
            abspath: &abspath,
            add_paths: &add_paths,
        };
        let mut ev = Evaluator::new(self.source.version, &files);
        ev.check_quant = settings.check_quant;
        let doc = self.doc_pos();
        let eval_err = |e| RunError::from_eval(e, &doc);

        match node.kind {
            NodeKind::Scatter(s) => {
                let v = ev.eval(&s.expr, &env).map_err(eval_err)?;
                let Data::Array(a) = &v.data else {
                    return Err(RunError::runtime("scatter expression isn't an array"));
                };
                let array: Vec<Option<Value>> = a.items.iter().cloned().map(Some).collect();
                self.scatter(job.node, &s.variable, array, &job.scatter_stack);
                Ok(Done::Values(Bindings::new()))
            }
            NodeKind::Conditional(c) => {
                let v = ev.eval(&c.expr, &env).map_err(eval_err)?;
                let array = match v.data {
                    Data::Boolean(true) => vec![None],
                    _ => Vec::new(),
                };
                self.scatter(job.node, "", array, &job.scatter_stack);
                Ok(Done::Values(Bindings::new()))
            }
            NodeKind::Decl { decl, .. } => {
                let value = if let Some(v) = self.inputs.resolve(&decl.name) {
                    v.clone()
                } else if let Some(e) = &decl.expr {
                    let v = ev.eval(e, &env).map_err(eval_err)?;
                    let v = v.coerce(&decl.ty).map_err(eval_err)?;
                    if self.source.version >= Version::V1_2 {
                        // paths relative to the source
                        let (v, source_paths, add_paths) = resolve_source_relative_paths(
                            &self.settings,
                            &source_dir(&self.source.abspath),
                            &v,
                            &decl.ty,
                            &format!("workflow declaration {}", decl.name),
                        )?;
                        self.allowlist.borrow_mut().extend(source_paths);
                        self.add_paths.borrow_mut().update(&add_paths);
                        v
                    } else {
                        v
                    }
                } else {
                    Value::null()
                };
                warn_struct_extra(&self.logger, &decl.name, &value);
                let desc = format!("workflow declaration {}", decl.name);
                let value = {
                    let allowlist = self.allowlist.borrow();
                    rewrite_value_paths(&value, &mut |p, isdir| {
                        resolve_workflow_path(&self.settings, &allowlist, &desc, p, isdir, true)
                    })?
                };
                let value = match value.coerce(&decl.ty) {
                    Ok(v) => v,
                    Err(e) if e.kind == EvalErrorKind::FileNotFound => {
                        return Err(RunError::input(format!(
                            "File/Directory path not found in workflow declaration {}",
                            decl.name
                        )));
                    }
                    Err(e) => return Err(eval_err(e)),
                };
                Ok(Done::Values(Bindings::new().bind(decl.name.clone(), value)))
            }
            NodeKind::Outputs => {
                let allowlist = self.allowlist.borrow();
                let env = rewrite_env_paths(&env, &mut |p, isdir| {
                    resolve_workflow_path(
                        &self.settings,
                        &allowlist,
                        "workflow output",
                        p,
                        isdir,
                        false,
                    )
                })?;
                Ok(Done::Values(env))
            }
            NodeKind::Call(call) => {
                let mut inputs: Env = Bindings::new();
                for (name, e) in &call.inputs {
                    inputs = inputs.bind(name.clone(), ev.eval(e, &env).map_err(eval_err)?);
                }
                for (name, v) in self.inputs.enter_namespace(&call.name).iter() {
                    inputs = inputs.bind(name, v.clone());
                }
                let inputs = self.postprocess_call_inputs(call, &inputs, &eval_err)?;
                self.logger
                    .notice(msg!("ready", job = job_id, callee = call.callee.name()));
                self.logger.info(msg!(
                    "input",
                    job = job_id,
                    values = abbreviated(env_json(&inputs))
                ));
                Ok(Done::Call(CallInstructions {
                    id: job_id.to_string(),
                    call,
                    inputs,
                }))
            }
            NodeKind::Gather { .. } => unreachable!(),
        }
    }

    /// miniwdl's `_postprocess_call_inputs`.
    fn postprocess_call_inputs(
        &self,
        call: &Call,
        inputs: &Env,
        eval_err: &dyn Fn(ugc_wdl_lang::value::EvalError) -> RunError,
    ) -> Result<Env, RunError> {
        let coerce = |inputs: &Env| -> Result<Env, ugc_wdl_lang::value::EvalError> {
            let mut out: Vec<(String, Value)> = Vec::new();
            for (name, v) in inputs.iter() {
                let v = match call.callee.interface().input(name) {
                    Some(d) => {
                        let ty = if d.default.is_some() {
                            d.ty.with_optional(true)
                        } else {
                            d.ty.clone()
                        };
                        v.coerce(&ty)?
                    }
                    None => v.clone(),
                };
                out.push((name.to_string(), v));
            }
            let mut ans = Bindings::new();
            for (name, v) in out.into_iter().rev() {
                ans = ans.bind(name, v);
            }
            Ok(ans)
        };
        let mut inputs = coerce(inputs).map_err(eval_err)?;
        if self.source.version >= Version::V1_2 {
            // paths relative to the (calling workflow's) source
            let dir = source_dir(&self.source.abspath);
            let mut out: Vec<(String, Value)> = Vec::new();
            for (name, v) in inputs.iter() {
                let v = match call.callee.interface().input(name) {
                    Some(d) => {
                        let ty = if d.default.is_some() {
                            d.ty.with_optional(true)
                        } else {
                            d.ty.clone()
                        };
                        let desc = format!("call {} input {name}", call.name);
                        let (v, source_paths, add_paths) =
                            resolve_source_relative_paths(&self.settings, &dir, v, &ty, &desc)?;
                        self.allowlist.borrow_mut().extend(source_paths);
                        self.add_paths.borrow_mut().update(&add_paths);
                        v
                    }
                    None => v.clone(),
                };
                out.push((name.to_string(), v));
            }
            inputs = Bindings::new();
            for (name, v) in out.into_iter().rev() {
                inputs = inputs.bind(name, v);
            }
        }
        let desc = format!("call {} input", call.name);
        let inputs = {
            let allowlist = self.allowlist.borrow();
            rewrite_env_paths(&inputs, &mut |p, isdir| {
                resolve_workflow_path(&self.settings, &allowlist, &desc, p, isdir, true)
            })?
        };
        match coerce(&inputs) {
            Ok(v) => Ok(v),
            Err(e) if e.kind == EvalErrorKind::FileNotFound => Err(RunError::input(format!(
                "File/Directory path not found in call {} input",
                call.name
            ))),
            Err(e) => Err(eval_err(e)),
        }
    }

    /// Schedule the body of a section for each element of `array` (`None` for a
    /// conditional's one element), and its gathers (miniwdl's `_scatter`).
    fn scatter(
        &mut self,
        section: usize,
        variable: &str,
        array: Vec<Option<Value>>,
        scatter_stack: &[(String, String, Value)],
    ) {
        let body = self.graph.nodes[section].body.clone();
        let gathers = self.graph.nodes[section].gathers.clone();
        // for each body node (and gather within), the jobs scheduled for it
        let mut multiplex: HashMap<String, BTreeSet<String>> = HashMap::new();
        for &b in &body {
            multiplex.insert(self.graph.nodes[b].id.clone(), BTreeSet::new());
            for &g in &self.graph.nodes[b].gathers {
                multiplex.insert(self.graph.nodes[g].id.clone(), BTreeSet::new());
            }
        }
        let digits = if array.len() > 1 {
            (array.len() - 1).to_string().len()
        } else {
            1
        };
        let tags = scatter_tags(&array, self.settings.scatter_tag_max);
        for (i, item) in array.into_iter().enumerate() {
            let mut stack_i = scatter_stack.to_vec();
            if let Some(v) = item {
                let mut index = format!("{i:0digits$}");
                if !tags[i].is_empty() {
                    index.push('-');
                    index.push_str(&tags[i]);
                }
                stack_i.push((index, variable.to_string(), v));
            }
            let indices: Vec<String> = stack_i.iter().map(|(i, _, _)| i.clone()).collect();
            for &b in &body {
                let node = &self.graph.nodes[b];
                debug_assert_eq!(indices.len(), node.scatter_depth);
                let job_id = append_indices(&node.id, &indices);
                let mut deps = BTreeSet::new();
                for d in &node.deps {
                    let depth = self
                        .graph
                        .get(d)
                        .map_or(0, |n| self.graph.nodes[n].scatter_depth);
                    deps.insert(append_indices(d, &indices[..depth]));
                }
                let node_id = node.id.clone();
                let sub_gathers: Vec<String> = node
                    .gathers
                    .iter()
                    .map(|&g| self.graph.nodes[g].id.clone())
                    .collect();
                self.schedule(
                    job_id.clone(),
                    Job {
                        node: b,
                        deps,
                        scatter_stack: stack_i.clone(),
                    },
                );
                multiplex.get_mut(&node_id).expect("body").insert(job_id);
                for g in sub_gathers {
                    let id = append_indices(&g, &indices);
                    multiplex.get_mut(&g).expect("gather").insert(id);
                }
            }
        }
        let outer: Vec<String> = scatter_stack.iter().map(|(i, _, _)| i.clone()).collect();
        for g in gathers {
            let NodeKind::Gather { referee, .. } = self.graph.nodes[g].kind else {
                unreachable!()
            };
            let referee_id = &self.graph.nodes[referee].id;
            let deps = multiplex.remove(referee_id).unwrap_or_default();
            let id = append_indices(&self.graph.nodes[g].id, &outer);
            self.schedule(
                id,
                Job {
                    node: g,
                    deps,
                    scatter_stack: scatter_stack.to_vec(),
                },
            );
        }
    }

    /// Gather the values of a section's jobs (miniwdl's `_gather`).
    fn gather(&self, section: usize, final_referee: usize, deps: &BTreeSet<String>) -> Env {
        let scatter = matches!(self.graph.nodes[section].kind, NodeKind::Scatter(_));
        let (ns, names): (Option<&str>, Vec<String>) = match self.graph.nodes[final_referee].kind {
            NodeKind::Decl { decl, .. } => (None, vec![decl.name.clone()]),
            NodeKind::Call(call) => (
                Some(call.name.as_str()),
                call.callee
                    .interface()
                    .outputs
                    .iter()
                    .map(|(n, _)| n.clone())
                    .collect(),
            ),
            _ => unreachable!("gathers end at a declaration or call"),
        };
        let mut ans: Env = Bindings::new();
        for name in names {
            let key = match ns {
                Some(ns) => format!("{ns}.{name}"),
                None => name,
            };
            let values: Vec<Value> = deps
                .iter()
                .map(|d| {
                    self.job_outputs[d]
                        .resolve(&key)
                        .cloned()
                        .unwrap_or_else(Value::null)
                })
                .collect();
            let rhs = if scatter {
                let item_type = values.first().map_or_else(Type::any, Value::ty);
                Value::array(item_type, values)
            } else {
                values.into_iter().next().unwrap_or_else(Value::null)
            };
            ans = ans.bind(key, rhs);
        }
        ans
    }
}

enum Done<'w> {
    Values(Env),
    Call(CallInstructions<'w>),
}

fn append_indices(id: &str, indices: &[String]) -> String {
    let mut s = id.to_string();
    for i in indices {
        s.push('-');
        s.push_str(i);
    }
    s
}

fn env_json(env: &Env) -> Json {
    values_to_json(env, "").unwrap_or(Json::Null)
}

/// Readable names for scatter elements, used in job ids (miniwdl's
/// `_scatter_tags`).
pub fn scatter_tags(array: &[Option<Value>], max_tag: i64) -> Vec<String> {
    let mut any = false;
    let mut items: Vec<Vec<String>> = Vec::new();
    for (i, item) in array.iter().enumerate() {
        match item {
            Some(v) if !v.is_null() && !matches!(v.data, Data::Int(k) if k == i as i64) => {
                let text = v.to_json().map(|j| j.dumps(None)).unwrap_or_default();
                items.push(split_delimiters(&text));
                any = true;
            }
            _ => items.push(Vec::new()),
        }
    }
    if !any || max_tag <= 0 {
        return vec![String::new(); array.len()];
    }
    let lcp = longest_common_prefix(&items);
    if lcp > 0 {
        items = items.into_iter().map(|item| item[lcp..].to_vec()).collect();
    }
    let reversed: Vec<Vec<String>> = items
        .iter()
        .map(|item| item.iter().rev().cloned().collect())
        .collect();
    let lcs = longest_common_prefix(&reversed);
    if lcs > 0 {
        items = items
            .into_iter()
            .map(|item| item[..item.len() - lcs].to_vec())
            .collect();
    }
    let tags: Vec<String> = items.iter().map(|item| item.concat()).collect();
    let max_tag = max_tag as usize;
    let unique = |tags: &[String]| {
        let nonempty = tags.iter().filter(|t| !t.is_empty()).count();
        let distinct: HashSet<&String> = tags.iter().filter(|t| !t.is_empty()).collect();
        nonempty == distinct.len()
    };
    let prefixes: Vec<String> = tags
        .iter()
        .map(|t| {
            let p: String = t.chars().take(max_tag).collect();
            p.trim_end_matches('-').to_string()
        })
        .collect();
    if unique(&prefixes) {
        return prefixes;
    }
    let suffixes: Vec<String> = tags
        .iter()
        .map(|t| {
            let n = t.chars().count();
            let s: String = t.chars().skip(n.saturating_sub(max_tag)).collect();
            s.trim_start_matches('-').to_string()
        })
        .collect();
    if unique(&suffixes) {
        suffixes
    } else {
        vec![String::new(); items.len()]
    }
}

/// Python's `regex.split("[^0-9a-zA-Z_]+", text)`.
fn split_delimiters(text: &str) -> Vec<String> {
    let mut out = vec![String::new()];
    let mut in_delim = false;
    for c in text.chars() {
        if c.is_ascii_alphanumeric() || c == '_' {
            if in_delim {
                out.push(String::new());
                in_delim = false;
            }
            out.last_mut().expect("nonempty").push(c);
        } else {
            in_delim = true;
        }
    }
    if in_delim {
        out.push(String::new());
    }
    out
}

fn longest_common_prefix(items: &[Vec<String>]) -> usize {
    let mut ans = 0;
    for (i, item) in items.iter().enumerate() {
        if i == 0 {
            ans = item.len();
        } else {
            ans = ans.min(item.len());
            let prev = &items[i - 1];
            let mut j = 0;
            while j < ans && item[j] == prev[j] {
                j += 1;
            }
            ans = j;
        }
        if ans == 0 {
            return 0;
        }
    }
    ans
}

/// A workflow being run.
pub struct WorkflowRun<'w> {
    pub run_id: String,
    pub workflow: &'w Workflow,
    pub source: Source,
    pub run_dir: String,
    pub logger: Logger,
    log_files: Vec<LogFile>,
    /// Whether this is the workflow the user runs, whose log goes on to the
    /// end of the run.
    top_level: bool,
    pub state: StateMachine<'w>,
    settings: Rc<Settings>,
}

impl<'w> WorkflowRun<'w> {
    /// Create the run directory and log, write `inputs.json`, and set up the
    /// state machine. `top_level` is for the workflow the user runs, which gets
    /// the `_LAST` link.
    #[allow(clippy::too_many_arguments)]
    pub fn create(
        settings: Rc<Settings>,
        logger_prefix: &Logger,
        workflow: &'w Workflow,
        source: Source,
        inputs: &Env,
        run_id: &str,
        parent_dir: Option<&str>,
        top_level: bool,
        cache: Rc<CallCache>,
    ) -> Result<WorkflowRun<'w>, RunError> {
        let run_dir = provision_run_dir(&workflow.name, parent_dir, top_level)
            .map_err(|(e, path)| RunError::os(&e, &path))?;
        let logger = logger_prefix.child(&format!("w:{run_id}"));
        let logfile = py::join(&run_dir, "workflow.log");
        let mut log_files = vec![
            logger
                .add_file(&logfile, false)
                .map_err(|e| RunError::os(&e, &logfile))?,
        ];
        if top_level {
            // (until the process exits)
            std::mem::forget(lock_for_run(&logfile));
        }
        if settings.log_json {
            let json = format!("{logfile}.json");
            log_files.push(logger.add_file(&json, true).map_err(at(&json))?);
        }
        logger.notice(msg!(
            "workflow start",
            name = workflow.name,
            source = source.uri,
            line = workflow.pos.line,
            column = workflow.pos.column,
            dir = run_dir
        ));
        write_values_json(inputs, &py::join(&run_dir, "inputs.json"), &workflow.name)?;
        let state = StateMachine::new(
            logger.clone(),
            &run_dir,
            workflow,
            source.clone(),
            settings.clone(),
            inputs,
            cache,
        );
        Ok(WorkflowRun {
            run_id: run_id.to_string(),
            workflow,
            source,
            run_dir,
            logger,
            log_files,
            top_level,
            state,
            settings,
        })
    }

    pub fn exe(&self) -> Exe {
        Exe {
            task: false,
            name: self.workflow.name.clone(),
            pos: self.source.pos(self.workflow.pos),
        }
    }

    /// For the top-level workflow, once it's not found in the call cache: log
    /// the version.
    pub fn log_version(&self) {
        self.logger.notice(msg!(
            "ugc-wdl",
            version = format!("v{}", env!("CARGO_PKG_VERSION")),
            uname = uname()
        ));
    }

    /// Link the outputs, write `outputs.json`, and store the outputs in the call
    /// cache under `cache_key`, once the state machine is done.
    pub fn finish(
        &mut self,
        cache: &CallCache,
        cache_key: &str,
        inputs: &Env,
    ) -> Result<Env, RunError> {
        let outputs = self.state.outputs().expect("finished").clone();
        let (outputs, trees) = link_outputs(
            cache,
            &self.logger,
            &outputs,
            &self.run_dir,
            self.settings.output_hardlinks,
            self.settings.use_relative_output_paths,
        )?;
        for (tree, files) in trees.iter().zip(super::filework::link_trees(&trees)?) {
            if let Some(m) = super::filework::on_another_file_system(tree, files) {
                self.logger.warning(m);
            }
        }
        warn_output_basename_collisions(&self.logger, &outputs);
        write_values_json(
            &outputs,
            &py::join(&self.run_dir, "outputs.json"),
            &self.workflow.name,
        )?;
        self.logger.notice("done");
        let add_paths = self.state.add_paths.borrow().clone();
        cache.put(cache_key, &outputs, &self.run_dir, inputs, &add_paths)?;
        self.close_logs();
        Ok(outputs)
    }

    /// Finish with outputs found in the call cache: link them and write
    /// `outputs.json`, without running anything.
    pub fn finish_cached(&mut self, cached: &Env) -> Result<(), RunError> {
        for (name, _) in &self.workflow.interface.outputs {
            let v = cached.resolve(name).expect("checked by the cache");
            let j = v.to_json().unwrap_or(Json::Null);
            self.logger
                .info(msg!("cached output", name = name, value = abbreviated(j)));
        }
        let (_, trees) = link_outputs(
            &self.state.cache.clone(),
            &self.logger,
            cached,
            &self.run_dir,
            self.settings.output_hardlinks,
            self.settings.use_relative_output_paths,
        )?;
        for (tree, files) in trees.iter().zip(super::filework::link_trees(&trees)?) {
            if let Some(m) = super::filework::on_another_file_system(tree, files) {
                self.logger.warning(m);
            }
        }
        write_values_json(
            cached,
            &py::join(&self.run_dir, "outputs.json"),
            &self.workflow.name,
        )?;
        self.logger.notice("done (cached)");
        self.close_logs();
        Ok(())
    }

    /// Log the failure, write `error.json`, and return the `RunFailed` error for
    /// the caller.
    pub fn fail(&mut self, exn: RunError) -> RunError {
        let wrapper = RunError::run_failed(self.exe(), &self.run_id, &self.run_dir, exn.clone());
        let error_json = Json::Object(wrapper.json()).dumps(Some(2));
        if let Err(e) = write_atomic(&error_json, &py::join(&self.run_dir, "error.json"), "\n") {
            self.logger.critical(msg!(
                "failed to write error.json",
                dir = self.run_dir,
                message = e.to_string()
            ));
        }
        if !matches!(exn.class, Class::RunFailed { .. }) {
            let mut fields = vec![("dir".to_string(), Json::Str(self.run_dir.clone()))];
            fields.extend(exn.json());
            self.logger
                .error(super::log::Msg::structured(wrapper.message.clone(), fields));
        } else if !exn.cause.as_ref().is_some_and(|c| c.is_terminated()) {
            self.logger.error(msg!(
                "call failure propagating",
                from = exn.run_id().unwrap_or_default(),
                dir = self.run_dir
            ));
        }
        // The log of the workflow the user runs takes the lines of everything
        // in it, and with `fail_fast` off its tasks go on after it has
        // failed: so it stays open to the end, as miniwdl's does (which
        // waits for them before letting go of the file).
        if !self.top_level {
            self.close_logs();
        }
        wrapper
    }

    fn close_logs(&mut self) {
        for f in self.log_files.drain(..) {
            self.logger.hub().close(f);
        }
    }
}

/// `" ".join(os.uname())`
pub fn uname() -> String {
    // SAFETY: utsname is plain data, filled in by uname.
    let mut u: libc::utsname = unsafe { std::mem::zeroed() };
    if unsafe { libc::uname(&mut u) } != 0 {
        return String::new();
    }
    let field = |f: &[libc::c_char]| {
        let bytes: Vec<u8> = f
            .iter()
            .take_while(|c| **c != 0)
            .map(|c| *c as u8)
            .collect();
        String::from_utf8_lossy(&bytes).into_owned()
    };
    [
        field(&u.sysname),
        field(&u.nodename),
        field(&u.release),
        field(&u.version),
        field(&u.machine),
    ]
    .join(" ")
}

#[cfg(test)]
mod tests {
    use super::*;

    fn s(x: &str) -> Option<Value> {
        Some(Value::string(x))
    }

    #[test]
    fn tags_name_scatter_elements() {
        assert_eq!(
            scatter_tags(&[s("sample_A.bam"), s("sample_B.bam")], 64),
            vec!["sample_A", "sample_B"]
        );
        assert_eq!(
            scatter_tags(&[Some(Value::int(0)), Some(Value::int(1))], 64),
            vec!["", ""]
        );
        assert_eq!(scatter_tags(&[s("x"), s("x")], 64), vec!["", ""]);
        assert_eq!(
            scatter_tags(&[s("abcdef1"), s("abcdef2")], 3),
            vec!["ef1", "ef2"]
        );
        assert_eq!(
            scatter_tags(&[s("1abcdef"), s("2abcdef")], 3),
            vec!["1ab", "2ab"]
        );
        assert_eq!(scatter_tags(&[s("a.1"), s("a.2")], 3), vec!["1", "2"]);
        assert_eq!(scatter_tags(&[s("xx1yy"), s("xx2yy")], 0), vec!["", ""]);
        assert_eq!(split_delimiters("\"a b\""), vec!["", "a", "b", ""]);
    }
}
