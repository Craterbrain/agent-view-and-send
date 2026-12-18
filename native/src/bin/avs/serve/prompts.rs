//! Claude Code's prompts, answered from the phone.
//!
//! Claude Code on this PC runs `avs hook claude` when it would stop and wait for the person: a permission prompt (the
//! PermissionRequest hook, which also fires in bypass mode for the few things that still ask) or a question
//! (AskUserQuestion). The hook posts the prompt here and long-polls for the answer; the app shows it as a card and sends
//! the answer back. Nothing is kept on disk: a prompt lives only while its hook is waiting, and one whose hook stopped
//! polling (Claude Code went on, or was closed) disappears by itself.
use super::Shared;
use super::http::{Req, Resp, error, json, ok};
use avs_chat::store;
use hyper::Method;
use serde_json::{Map, Value, json};
use std::cell::RefCell;
use std::rc::Rc;
use std::time::Duration;
use tokio::sync::Notify;

const STALE: f64 = 60.; // seconds without a poll from the hook: it is gone, so is the prompt
const MAX_PENDING: usize = 20; // a runaway hook cannot fill memory

pub struct Item {
    pub id: String,
    pub kind: String,
    created: f64,
    polled: f64,
    pub title: String,
    pub detail: String,
    pub place: String,
    pub questions: Value,
    pub session: String,
    answer: Option<Value>,
    event: Rc<Notify>,
}

impl Item {
    fn public(&self) -> Value {
        json!({"id": self.id, "kind": self.kind, "created": self.created, "title": self.title, "detail": self.detail,
               "where": self.place, "questions": self.questions, "session": self.session})
    }

    /// The prompt as AVS Code shows it (id "h:<pid>"; answered through /api/cc/answer).
    pub fn ask(&self) -> Value {
        let question = self.kind == "question";
        json!({"t": "ask", "id": format!("h:{}", self.id), "sid": self.session, "tool": if question { "AskUserQuestion" } else { "" },
               "title": if question { String::new() } else { format!("Claude Code: {}", self.title) }, "reason": self.place,
               "input": if question { json!({"questions": self.questions}) } else { json!({"command": self.detail}) },
               "always": false, "question": question})
    }
}

#[derive(Default)]
pub struct Prompts {
    items: RefCell<Vec<Item>>,
}

fn text(v: Option<&Value>, max: usize) -> String {
    let s = match v {
        None | Some(Value::Null) => String::new(),
        Some(Value::String(s)) => s.clone(),
        Some(o) => o.to_string(),
    };
    store::chars(&s, max)
}

fn questions(qs: Option<&Value>) -> Value {
    let mut out = vec![];
    for q in qs.and_then(Value::as_array).into_iter().flatten().take(4) {
        if !q.is_object() {
            continue;
        }
        let options: Vec<Value> = q
            .get("options")
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
            .take(6)
            .filter(|o| o.is_object())
            .map(|o| json!({"label": text(o.get("label"), 200), "description": text(o.get("description"), 500)}))
            .collect();
        out.push(json!({"question": text(q.get("question"), 1000), "header": text(q.get("header"), 40),
                        "multiSelect": store::truthy(q.get("multiSelect")), "options": options}));
    }
    Value::Array(out)
}

impl Prompts {
    /// Drops the prompts whose hook stopped polling; returns their ids.
    fn prune(&self) -> Vec<String> {
        let now = store::now();
        let mut gone = vec![];
        self.items.borrow_mut().retain(|v| {
            let keep = now - v.polled <= STALE;
            if !keep {
                v.event.notify_waiters();
                gone.push(v.id.clone());
            }
            keep
        });
        gone
    }

    fn add(&self, prompt: &Map<String, Value>) -> Result<(String, Vec<String>), String> {
        let gone = self.prune();
        if self.items.borrow().len() >= MAX_PENDING {
            return Err("too many prompts waiting".into());
        }
        let kind = prompt.get("kind").and_then(Value::as_str).unwrap_or("");
        if kind != "permission" && kind != "question" {
            return Err("kind must be permission or question".into());
        }
        let id = store::token_urlsafe::<9>();
        let now = store::now();
        self.items.borrow_mut().push(Item {
            id: id.clone(),
            kind: kind.into(),
            created: now,
            polled: now,
            title: text(prompt.get("title"), 200),
            detail: text(prompt.get("detail"), 4000),
            place: text(prompt.get("where"), 200),
            questions: questions(prompt.get("questions")),
            session: text(prompt.get("session"), 64),
            answer: None,
            event: Rc::new(Notify::new()),
        });
        Ok((id, gone))
    }

    /// The prompts still waiting, oldest first (for /api/state).
    pub fn pending(&self) -> Value {
        self.prune();
        let items = self.items.borrow();
        let mut v: Vec<&Item> = items.iter().filter(|i| i.answer.is_none()).collect();
        v.sort_by(|a, b| a.created.total_cmp(&b.created));
        Value::Array(v.iter().map(|i| i.public()).collect())
    }

    /// Prompts as AVS Code shows them, and the ids pruned on the way.
    pub fn asks(&self) -> (Vec<Value>, Vec<String>) {
        let gone = self.prune();
        let items = self.items.borrow();
        let mut v: Vec<&Item> = items.iter().filter(|i| i.answer.is_none()).collect();
        v.sort_by(|a, b| a.created.total_cmp(&b.created));
        (v.iter().map(|i| i.ask()).collect(), gone)
    }

    pub fn exists(&self, pid: &str) -> bool {
        self.items.borrow().iter().any(|i| i.id == pid)
    }

    /// What the phone sent, checked against the prompt: {"pc": true} hands it back to the PC's own prompt.
    pub fn answer(&self, pid: &str, value: &Value) -> bool {
        let mut items = self.items.borrow_mut();
        let Some(item) = items.iter_mut().find(|i| i.id == pid) else { return false };
        if item.answer.is_some() {
            return false;
        }
        let pc = json!({"pc": true});
        let ans = match value {
            Value::Object(v) if store::truthy(v.get("pc")) => pc,
            Value::Object(v) if item.kind == "permission" => {
                json!({"allow": v.get("allow") == Some(&Value::Bool(true)), "note": text(v.get("note"), 500)})
            }
            Value::Object(v) => match v.get("answers") {
                Some(Value::Object(answers)) => {
                    let known: Vec<&str> = item.questions.as_array().into_iter().flatten().filter_map(|q| q["question"].as_str()).collect();
                    let picked: Map<String, Value> = answers
                        .iter()
                        .filter(|(k, _)| known.contains(&k.as_str()))
                        .map(|(k, v)| (k.clone(), json!(text(Some(v), 1000))))
                        .collect();
                    json!({"answers": picked})
                }
                _ => pc,
            },
            _ => pc,
        };
        item.answer = Some(ans);
        item.event.notify_waiters();
        true
    }

    async fn wait(&self, pid: &str, seconds: f64) -> Value {
        let event = {
            let mut items = self.items.borrow_mut();
            let Some(item) = items.iter_mut().find(|i| i.id == pid) else { return json!({"state": "gone"}) };
            item.polled = store::now();
            item.event.clone()
        };
        let waiting = self.items.borrow().iter().any(|i| i.id == pid && i.answer.is_none());
        if waiting {
            let _ = tokio::time::timeout(Duration::from_secs_f64(seconds), event.notified()).await;
        }
        let mut items = self.items.borrow_mut();
        let Some(pos) = items.iter().position(|i| i.id == pid) else { return json!({"state": "gone"}) };
        items[pos].polled = store::now();
        match items[pos].answer.clone() {
            None => json!({"state": "pending"}),
            Some(a) => {
                items.remove(pos);
                json!({"state": "answered", "answer": a})
            }
        }
    }

    pub fn cancel(&self, pid: &str) {
        self.items.borrow_mut().retain(|i| {
            if i.id == pid {
                i.event.notify_waiters();
            }
            i.id != pid
        });
    }

    pub fn ask_of(&self, pid: &str) -> Option<(Value, String, String)> {
        self.items.borrow().iter().find(|i| i.id == pid).map(|i| (i.ask(), i.title.clone(), i.place.clone()))
    }
}

/// Tell AVS Code's phones that these prompts went away unanswered.
pub fn dropped(app: &Shared, gone: Vec<String>) {
    for pid in gone {
        app.cc.fan(&json!({"t": "resolved", "id": format!("h:{pid}")}));
    }
}

pub async fn route(app: &Shared, req: &mut Req, seg: &[&str], m: &Method) -> Resp {
    let p = &app.prompts;
    match (seg, m) {
        (["ask"], &Method::POST) => {
            let Ok(b) = req.bytes(1 << 20).await else { return error(400, "Request body too large") };
            let prompt = match serde_json::from_slice::<Value>(&b) {
                Ok(Value::Object(o)) => o,
                Ok(_) => return error(400, "kind must be permission or question"),
                Err(e) => return error(400, &e.to_string()),
            };
            let (pid, gone) = match p.add(&prompt) {
                Ok(x) => x,
                Err(e) => return error(400, &e),
            };
            dropped(app, gone);
            if let Some((ask, title, place)) = p.ask_of(&pid) {
                app.cc.fan(&ask);
                let where_ = if place.is_empty() { String::new() } else { format!(" · {place}") };
                app.notify("Claude Code is waiting", &format!("{title}{where_}"));
            }
            json(json!({"id": pid}))
        }
        (["wait", pid], &Method::GET) => {
            let s = req.q("s").and_then(|s| s.parse::<f64>().ok()).unwrap_or(25.).clamp(0., 50.);
            let r = p.wait(pid, s).await;
            json(r)
        }
        (["answer", pid], &Method::POST) => {
            let Ok(b) = req.bytes(1 << 20).await else { return error(400, "Request body too large") };
            let v: Value = serde_json::from_slice(&b).unwrap_or(Value::Null);
            if !p.answer(pid, &v) {
                return error(404, "Already answered, or Claude Code stopped waiting");
            }
            app.cc.fan(&json!({"t": "resolved", "id": format!("h:{pid}")}));
            ok()
        }
        ([pid], &Method::DELETE) => {
            p.cancel(pid);
            app.cc.fan(&json!({"t": "resolved", "id": format!("h:{pid}")}));
            ok()
        }
        _ => error(404, "Not Found"),
    }
}
