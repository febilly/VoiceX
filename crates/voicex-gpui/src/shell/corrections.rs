use super::{
    inputs::{hint, input, panel},
    *,
};
use crate::library::Request;
use gpui_kit::{
    Entity,
    component::input::{InputEvent, InputState},
};
use voicex_core::post_edit::learning::{Catalog, Change, Entry, Rule, Scope};

struct Form {
    previous: Option<String>,
    scope: Scope,
    before: Entity<InputState>,
    after: Entity<InputState>,
}

impl Form {
    fn new(entry: Option<&Entry>, w: &mut Window, cx: &mut Context<Shell>) -> Self {
        let before = cx.new(|cx| {
            InputState::new(w, cx)
                .placeholder(tr("错误写法"))
                .default_value(entry.map_or_else(String::new, |e| e.rule.before.clone()))
        });
        let after = cx.new(|cx| {
            InputState::new(w, cx)
                .placeholder(tr("正确写法"))
                .default_value(entry.map_or_else(String::new, |e| e.rule.after.clone()))
        });
        Self {
            previous: entry.map(|e| e.id.clone()),
            scope: entry.map_or_else(Scope::default, |e| e.rule.scope.clone()),
            before,
            after,
        }
    }
}

#[derive(Default)]
pub(super) struct Panel {
    catalog: Option<Catalog>,
    search: Option<Entity<InputState>>,
    form: Option<Form>,
    busy: bool,
    reset_form: bool,
    error: Option<String>,
    confirm: Option<String>,
}

impl Panel {
    pub(super) fn accept(&mut self, result: Result<Catalog, String>) {
        self.busy = false;
        match result {
            Ok(catalog) => {
                self.catalog = Some(catalog);
                self.error = None;
                if self.reset_form {
                    self.form = None;
                }
                self.confirm = None;
            }
            Err(error) => self.error = Some(error),
        }
        self.reset_form = false;
    }
}

fn scope_label(scope: &Scope, name: Option<&str>) -> String {
    if scope.global() {
        tr("所有应用（手动）").into()
    } else if let Some(name) = name {
        format!("{name} · {}", scope.platform)
    } else {
        format!("{} · {}", scope.app_key, scope.platform)
    }
}

fn status(entry: &Entry, active: bool) -> &'static str {
    if entry.disabled {
        tr("已禁用")
    } else if entry.conflict {
        tr("冲突或被覆盖")
    } else if !active {
        tr("已暂停")
    } else if entry.memory.asr_ready() {
        tr("LLM + ASR 热词候选")
    } else {
        tr("仅 LLM 参考")
    }
}

fn matches_query(entry: &Entry, query: &str) -> bool {
    query.is_empty()
        || [
            entry.rule.before.as_str(),
            entry.rule.after.as_str(),
            entry.rule.scope.app_key.as_str(),
            entry.app_name.as_deref().unwrap_or_default(),
        ]
        .iter()
        .any(|value| value.to_lowercase().contains(query))
}

impl Shell {
    pub(super) fn request_corrections(&mut self, change: Option<Change>) {
        if self.corrections.busy {
            return;
        }
        let reset_form = match &change {
            Some(Change::Save { .. }) => true,
            Some(Change::Delete(id)) => self
                .corrections
                .form
                .as_ref()
                .is_some_and(|form| form.previous.as_ref() == Some(id)),
            _ => false,
        };
        if self
            .bus
            .try_send(Event::Query(Request::Corrections(change)))
            .is_ok()
        {
            self.corrections.busy = true;
            self.corrections.reset_form = reset_form;
            self.corrections.error = None;
        } else {
            self.corrections.accept(Err(tr("请求失败，请重试").into()));
        }
    }

    fn submit_correction(&mut self, cx: &mut Context<Self>) {
        let Some(form) = self.corrections.form.as_ref() else {
            return;
        };
        if form.before.read(cx).is_composing() || form.after.read(cx).is_composing() {
            return;
        }
        let change = Change::Save {
            previous: form.previous.clone(),
            rule: Rule {
                scope: form.scope.clone(),
                before: form.before.read(cx).value().trim().to_owned(),
                after: form.after.read(cx).value().trim().to_owned(),
            },
        };
        self.request_corrections(Some(change));
        cx.notify();
    }

    pub(super) fn correction_section(
        &mut self,
        locked: bool,
        w: &mut Window,
        cx: &mut Context<Self>,
    ) -> Div {
        let search = self
            .corrections
            .search
            .get_or_insert_with(|| {
                let search = cx.new(|cx| InputState::new(w, cx).placeholder(tr("搜索词条或应用")));
                cx.subscribe_in(&search, w, |_, _, event: &InputEvent, _, cx| {
                    if matches!(event, InputEvent::Change) {
                        cx.notify();
                    }
                })
                .detach();
                search
            })
            .clone();
        let query = search.read(cx).value().trim().to_lowercase();
        let form = self
            .corrections
            .form
            .get_or_insert_with(|| Form::new(None, w, cx));
        let editing = form.previous.is_some();
        let form_scope = scope_label(&form.scope, None);
        let before = form.before.clone();
        let after = form.after.clone();
        let busy = self.corrections.busy;
        let locked = locked || busy || self.corrections.catalog.is_none();
        let enabled = self
            .inputs
            .settings
            .as_ref()
            .is_some_and(|s| s.polish.learning);
        let tracking = self
            .corrections
            .catalog
            .as_ref()
            .is_some_and(|c| c.tracking);
        let active = enabled && tracking;
        let warning = if !enabled {
            Some(tr("自动纠错学习尚未开启，请在 LLM 设置中打开。"))
        } else if !tracking {
            Some(tr("修改记录尚未开启，请在历史页面开启。"))
        } else {
            None
        };

        let mut list = div().flex().flex_col().gap_2();
        if let Some(catalog) = &self.corrections.catalog {
            let mut count = 0;
            for entry in &catalog.entries {
                if matches_query(entry, &query) {
                    count += 1;
                    list = list.child(self.correction_row(entry, active, locked, cx));
                }
            }
            if count == 0 {
                list = list.child(hint(
                    cx,
                    if query.is_empty() {
                        tr("暂无纠错记忆。修正听写结果后，符合条件的词条会出现在这里。")
                    } else {
                        tr("没有匹配的纠错记忆")
                    },
                ));
            }
        } else if busy {
            list = list.child(hint(cx, tr("正在加载…")));
        }

        div()
            .flex()
            .flex_col()
            .gap_3()
            .child(hint(
                cx,
                tr("自动记忆来自最近的本地修改记录；只作为模型参考，不强制替换。手动词条长期保留。"),
            ))
            .child(
                self.button(
                    "correction-debug",
                    tr(if crate::post_edit::diagnostics::debug_enabled() {
                        "关闭纠错调试悬浮窗"
                    } else {
                        "打开纠错调试悬浮窗"
                    }),
                    || Event::ToggleCorrectionDebug,
                )
                .ghost()
                .compact(),
            )
            .when_some(warning, |d, warning| {
                d.child(
                    div()
                        .flex()
                        .flex_col()
                        .gap_2()
                        .child(hint(cx, warning))
                        .child(
                            self.button("memory-settings", tr("前往设置"), move || {
                                Event::Inputs(crate::inputs::Action::Navigate(if enabled {
                                    Page::History
                                } else {
                                    Page::Polish
                                }))
                            })
                            .ghost()
                            .compact(),
                        ),
                )
            })
            .when_some(self.corrections.error.clone(), |d, error| {
                d.child(hint(cx, error).text_color(cx.theme().danger))
            })
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap_2()
                    .child(div().flex_1().min_w_0().child(input(&search).cleanable(true)))
                    .child(
                        Button::new("refresh-corrections")
                            .label(tr("刷新"))
                            .ghost()
                            .disabled(busy)
                            .on_click(cx.listener(|s, _, _, cx| {
                                s.request_corrections(None);
                                cx.notify();
                            })),
                    ),
            )
            .child(
                panel(cx)
                    .child(
                        div()
                            .flex()
                            .flex_col()
                            .gap_2()
                            .p_3()
                            .child(
                                div()
                                    .font_weight(FontWeight::SEMIBOLD)
                                    .child(if editing { tr("编辑词条") } else { tr("添加纠错词条") }),
                            )
                            .child(hint(cx, form_scope))
                            .child(
                                div()
                                    .flex()
                                    .gap_2()
                                    .items_center()
                                    .child(div().flex_1().min_w_0().child(input(&before).disabled(locked)))
                                    .child("→")
                                    .child(div().flex_1().min_w_0().child(input(&after).disabled(locked))),
                            )
                            .child(
                                div()
                                    .flex()
                                    .gap_2()
                                    .child(
                                        Button::new("save-correction")
                                            .label(if editing { tr("保存") } else { tr("添加") })
                                            .disabled(locked)
                                            .on_click(cx.listener(|s, _, _, cx| {
                                                s.submit_correction(cx);
                                            })),
                                    )
                                    .when(editing, |d| {
                                        d.child(
                                            Button::new("cancel-correction")
                                                .label(tr("取消"))
                                                .ghost()
                                                .disabled(busy)
                                                .on_click(cx.listener(|s, _, w, cx| {
                                                    s.corrections.form = Some(Form::new(None, w, cx));
                                                    cx.notify();
                                                })),
                                        )
                                    }),
                            ),
                    ),
            )
            .child(list)
            .child(hint(
                cx,
                tr("删除词条不会删除历史记录；被删除的自动词条不会重新出现，可手动添加恢复。"),
            ))
    }

    fn correction_row(
        &self,
        entry: &Entry,
        active: bool,
        locked: bool,
        cx: &mut Context<Self>,
    ) -> Div {
        let scope = scope_label(&entry.rule.scope, entry.app_name.as_deref());
        let id = entry.id.clone();
        let tag = if entry.memory.manual {
            tr("手动").to_owned()
        } else {
            tr_format!("学习 {} 次", "Learned {} times", entry.memory.count)
        };
        let meta = format!("{scope} · {tag} · {}", status(entry, active));
        let disabled = entry.disabled;
        let confirmed = self.corrections.confirm.as_ref() == Some(&id);
        let editing = entry.clone();
        let toggle = id.clone();
        let remove = id.clone();
        panel(cx).child(
            div()
                .flex()
                .flex_col()
                .gap_2()
                .p_3()
                .child(
                    div()
                        .flex()
                        .items_center()
                        .flex_wrap()
                        .gap_2()
                        .child(
                            div()
                                .text_color(cx.theme().muted_foreground)
                                .child(entry.rule.before.clone()),
                        )
                        .child("→")
                        .child(
                            div()
                                .font_weight(FontWeight::SEMIBOLD)
                                .child(entry.rule.after.clone()),
                        ),
                )
                .child(hint(cx, meta))
                .child(
                    div()
                        .flex()
                        .gap_2()
                        .child(
                            Button::new(format!("edit-correction-{id}"))
                                .label(tr("编辑"))
                                .ghost()
                                .compact()
                                .disabled(locked)
                                .on_click(cx.listener(move |s, _, w, cx| {
                                    s.corrections.form = Some(Form::new(Some(&editing), w, cx));
                                    s.corrections.confirm = None;
                                    cx.notify();
                                })),
                        )
                        .child(
                            Button::new(format!("toggle-correction-{id}"))
                                .label(if disabled { tr("启用") } else { tr("禁用") })
                                .ghost()
                                .compact()
                                .disabled(locked)
                                .on_click(cx.listener(move |s, _, _, cx| {
                                    s.request_corrections(Some(Change::SetDisabled {
                                        id: toggle.clone(),
                                        disabled: !disabled,
                                    }));
                                    cx.notify();
                                })),
                        )
                        .child(
                            Button::new(format!("delete-correction-{id}"))
                                .label(if confirmed {
                                    tr("确认删除")
                                } else {
                                    tr("删除")
                                })
                                .ghost()
                                .compact()
                                .disabled(locked)
                                .on_click(cx.listener(move |s, _, _, cx| {
                                    if s.corrections.confirm.as_ref() == Some(&remove) {
                                        s.request_corrections(Some(Change::Delete(remove.clone())));
                                    } else {
                                        s.corrections.confirm = Some(remove.clone());
                                    }
                                    cx.notify();
                                })),
                        ),
                ),
        )
    }
}
