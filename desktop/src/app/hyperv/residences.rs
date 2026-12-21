//! A copied VM draft and an address-book draft never share input entities.
mod probe;
#[cfg(test)]
mod tests;
mod views;
use super::{Desktop, MessageDialog, editor::field};
use crate::app::drafts::residential_value;
use gpui_kit::component::{
    WindowExt as _,
    input::{InputEvent, InputState, TextareaState},
};
use gpui_kit::{prelude::*, *};
use serde_json::{Value, json};
use std::{io::Read, path::Path, sync::mpsc::Receiver, time::Instant};
use wsl_proxyctl::hyperv_desktop::residences::{Book, Item, Line, machine_lines, parse_lines};

pub(super) struct Fields {
    watches: Vec<Subscription>,
    http: bool,
    ip: Entity<InputState>,
    port: Entity<InputState>,
    user: Entity<InputState>,
    password: Entity<InputState>,
}
fn input(
    text: &str,
    hint: &'static str,
    secret: bool,
    w: &mut Window,
    cx: &mut Context<Desktop>,
) -> Entity<InputState> {
    cx.new(|cx| {
        let mut s = InputState::new(w, cx).placeholder(hint);
        s.set_value(text.to_owned(), w, cx);
        if secret {
            s.set_masked(true, w, cx);
        }
        s
    })
}
impl Fields {
    pub(super) fn new(v: &Value, w: &mut Window, cx: &mut Context<Desktop>) -> Self {
        let port = v["port"]
            .as_u64()
            .filter(|n| *n > 0)
            .map(|n| n.to_string())
            .unwrap_or_default();
        let mut fields = Self {
            watches: Vec::new(),
            http: v["protocol"] == "http",
            ip: input(v["ip"].as_str().unwrap_or(""), "IPv4 或域名", false, w, cx),
            port: input(&port, "1–65535", false, w, cx),
            user: input(
                v["username"].as_str().unwrap_or(""),
                "代理用户名",
                false,
                w,
                cx,
            ),
            password: input(
                v["password"].as_str().unwrap_or(""),
                "代理密码",
                true,
                w,
                cx,
            ),
        };
        // Updating an input normally repaints its own view only. The parent
        // also owns the check button and must drop a previous result at once.
        for input in [&fields.ip, &fields.port, &fields.user, &fields.password] {
            fields.watches.push(cx.subscribe(input, |_, _, event, cx| {
                if matches!(event, InputEvent::Change) {
                    cx.notify();
                }
            }));
        }
        fields
    }
    pub(super) fn value(&self, cx: &App) -> Result<Value, &'static str> {
        let txt = |s: &Entity<InputState>| s.read(cx).value().to_string();
        residential_value(
            if self.http { "http" } else { "socks5" },
            txt(&self.ip).trim(),
            txt(&self.port).trim(),
            &txt(&self.user),
            &txt(&self.password),
        )
    }
    fn line(&self, cx: &App) -> Result<Line, &'static str> {
        let line: Line = serde_json::from_value(self.value(cx)?).map_err(|_| "请检查代理配置。")?;
        line.validate()?;
        Ok(line)
    }
}
enum Draft {
    One {
        index: Option<usize>,
        name: Entity<InputState>,
        fields: Fields,
    },
    Import(Entity<TextareaState>),
}

#[derive(Default)]
pub(super) struct Panel {
    book: Option<Book>,
    selected: usize,
    draft: Option<Draft>,
    message: Option<(bool, String)>,
    running: Option<(Line, Receiver<Value>)>,
    results: Vec<(Line, Value, Instant)>,
}

impl Panel {
    pub(super) fn editing(&self) -> bool {
        self.draft.is_some()
    }
    pub(super) fn busy(&self) -> bool {
        self.editing() || self.running.is_some()
    }
    fn rows(&self) -> &[Item] {
        self.book.as_ref().map_or(&[], |b| &b.rows)
    }
    fn refresh(&mut self) {
        if self.editing() {
            return;
        }
        self.message = None;
        self.book = Book::open()
            .map_err(|e| self.message = Some((true, e.to_owned())))
            .ok();
        self.selected = self.selected.min(self.rows().len().saturating_sub(1));
    }
    fn commit(&mut self, mut book: Book, index: usize, message: String) -> Result<(), String> {
        book.save()?;
        self.selected = index.min(book.rows.len().saturating_sub(1));
        self.results
            .retain(|(line, _, _)| book.rows.iter().any(|r| r.line == *line));
        self.book = Some(book);
        self.draft = None;
        self.message = Some((false, message));
        Ok(())
    }
    fn current(&self) -> Result<Book, String> {
        self.book.clone().ok_or_else(|| "请重新打开代理库。".into())
    }
    fn merge(&mut self, items: Vec<Item>, errors: usize) -> Result<(), String> {
        let mut book = self.current()?;
        let start = book.rows.len();
        let n = items.len();
        let added = book.merge(items)?;
        let mut msg = format!("已导入 {added} 条，跳过重复 {} 条。", n - added);
        if errors > 0 {
            msg.push_str(&format!("另有 {errors} 台环境读取失败。"));
        }
        if added == 0 {
            self.message = Some((errors > 0, msg));
            self.draft = None;
            return Ok(());
        }
        self.commit(book, start, msg)
    }
    fn save(&mut self, cx: &App) -> Result<(), String> {
        match &self.draft {
            Some(Draft::One {
                index,
                name,
                fields,
            }) => {
                let item = Item::new(&name.read(cx).value(), fields.line(cx)?)?;
                let mut book = self.current()?;
                let i = book.set(*index, item)?;
                self.commit(book, i, "已保存到代理库。现有环境配置保持不变。".into())
            }
            Some(Draft::Import(lines)) => {
                let items = parse_lines(&lines.read(cx).value())?
                    .into_iter()
                    .map(|line| Item::new("", line))
                    .collect::<Result<_, _>>()?;
                self.merge(items, 0)
            }
            None => Ok(()),
        }
    }
    fn delete(&mut self, index: usize, expected: &Item) -> Result<(), String> {
        let mut book = self.current()?;
        if self.editing() || self.selected != index || book.rows.get(index) != Some(expected) {
            return Err("代理选择已变化，请重新确认。".into());
        }
        book.rows.remove(index);
        self.commit(book, index, "已从代理库删除。现有环境配置保持不变。".into())
    }
    fn result(&mut self, r: Result<(), String>) {
        if let Err(e) = r {
            self.message = Some((true, e))
        }
    }
    fn check(&mut self, line: Line) {
        if self.running.is_some() {
            return;
        }
        self.message = None;
        let (tx, rx) = std::sync::mpsc::channel();
        let input = line.clone();
        let _ = std::thread::Builder::new()
            .name("residence-check".into())
            .spawn(move || {
                let _ =
                    tx.send(probe::run(&input).unwrap_or_else(|| json!({"error":"controller"})));
            });
        self.running = Some((line, rx));
    }
    pub(super) fn poll(&mut self) -> bool {
        use std::sync::mpsc::TryRecvError;
        let Some((line, rx)) = &self.running else {
            return false;
        };
        let result = match rx.try_recv() {
            Ok(value) => value,
            Err(TryRecvError::Empty) => return false,
            Err(TryRecvError::Disconnected) => json!({"error":"controller"}),
        };
        self.results.retain(|(l, _, _)| l != line);
        self.results
            .insert(0, (line.clone(), result, Instant::now()));
        self.results.truncate(32);
        self.running = None;
        true
    }
}

impl Desktop {
    pub(crate) fn open_residences(&mut self) {
        self.vm.lines.refresh()
    }
    fn edit_line(&mut self, index: Option<usize>, w: &mut Window, cx: &mut Context<Self>) {
        if self.vm.lines.editing() || self.exiting {
            return;
        }
        let item = index.and_then(|i| self.vm.lines.rows().get(i));
        if index.is_some() && item.is_none() {
            return;
        }
        let name = input(
            item.map_or("", |r| &r.name),
            "留空使用服务器和端口",
            false,
            w,
            cx,
        );
        let fields = Fields::new(&item.map_or(Value::Null, |r| json!(r.line)), w, cx);
        self.vm.lines.draft = Some(Draft::One {
            index,
            name,
            fields,
        });
        self.vm.lines.message = None;
        cx.notify()
    }
    fn delete_line(&mut self, w: &mut Window, cx: &mut Context<Self>) {
        let index = self.vm.lines.selected;
        let Some(item) = self.vm.lines.rows().get(index).cloned() else {
            return;
        };
        let view = cx.entity().clone();
        let text = format!(
            "从代理库删除「{}」？已配置此代理的虚拟机将继续使用原配置。",
            item.name
        );
        let dialog = MessageDialog::confirm(
            "line-delete-confirm",
            "删除住宅代理",
            "确认删除",
            move |_, cx| {
                view.update(cx, |this, cx| {
                    let r = this.vm.lines.delete(index, &item);
                    this.vm.lines.result(r);
                    cx.notify()
                })
            },
        );
        w.open_dialog(cx, move |d, _, cx| {
            dialog.render(d, div().text_sm().child(text.clone()), cx)
        })
    }
    fn import_file(&mut self, w: &mut Window, cx: &mut Context<Self>) {
        let Some(Draft::Import(area)) = &self.vm.lines.draft else {
            return;
        };
        let marker = area.clone();
        let before = marker.read(cx).value().to_string();
        let picker = cx.prompt_for_paths(PathPromptOptions {
            files: true,
            directories: false,
            multiple: false,
            prompt: Some("导入 UTF-8 代理列表".into()),
        });
        cx.spawn_in(w, async move |view, cx| {
            let Ok(Ok(Some(paths))) = picker.await else {
                return;
            };
            let Some(path) = paths.into_iter().next() else {
                return;
            };
            let value = cx
                .background_executor()
                .spawn(async move { read_file(&path) })
                .await;
            let _ = view.update_in(cx, |this, w, cx| {
                if !matches!(&this.vm.lines.draft,Some(Draft::Import(a)) if a==&marker)
                    || marker.read(cx).value().as_ref() != before
                {
                    return;
                }
                if let Some(text) = value {
                    marker.update(cx, |s, cx| s.set_value(text, w, cx));
                    this.vm.lines.message = None
                } else {
                    this.vm.lines.message =
                        Some((true, "请选择不超过 128 KiB 的 UTF-8 文件。".into()))
                }
                cx.notify();
            });
        })
        .detach()
    }
}
pub(super) fn read_file(path: &Path) -> Option<String> {
    let mut text = String::new();
    let n = std::fs::File::open(path)
        .ok()?
        .take(128 * 1024 + 1)
        .read_to_string(&mut text)
        .ok()?;
    (n <= 128 * 1024).then_some(text)
}
