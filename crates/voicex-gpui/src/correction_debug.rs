//! Explicit, non-activating live view of the existing post-edit observer.
//! No extra native text reads, persistence, or remote requests.
use crate::{Event, Lab, i18n::tr};
use gpui_kit::{
    App, Bounds, Context, Div, FontWeight, Window, WindowBackgroundAppearance, WindowBounds,
    WindowHandle, WindowKind, WindowOptions, component::ActiveTheme, div, prelude::*, px, size,
};
use std::time::Duration;
use unicode_segmentation::UnicodeSegmentation;
use voicex_desktop::post_edit::{
    diagnostics::{self, DebugSnapshot, Reason, Snapshot, Status},
    diff,
};

pub(crate) const WIDTH: f32 = 480.;
pub(crate) const HEIGHT: f32 = 580.;

pub(crate) fn description(snapshot: diagnostics::Snapshot) -> String {
    if snapshot.reason == Reason::CompositionActive {
        match snapshot.status {
            Status::Verifying => return tr("正在等待输入法组词结束…").into(),
            Status::Skipped => return tr("本次未观察：组词等待超时，请重新听写。").into(),
            _ => {}
        }
    }
    let text = match snapshot.status {
        Status::Disabled => tr("已关闭"),
        Status::Ready => tr("已开启，等待下一次普通听写"),
        Status::Verifying => tr("正在核对输入位置"),
        Status::Observing => tr("已确认基线，正在观察"),
        Status::ObservedUnchanged => tr("观察结束：未观察到净修改"),
        Status::ObservedEdited => tr("观察结束：观察到净修改"),
        Status::Partial => tr("未能完整观察"),
        Status::Ambiguous => tr("文字范围无法确定"),
        Status::BaselineUnavailable => tr("未能确认输入基线"),
        Status::Skipped => tr("本次未观察"),
        Status::ReadFailed => tr("读取失败"),
    };
    let reason = reason_label(snapshot.reason);
    let mut out = text.to_owned();
    if !reason.is_empty() {
        out.push_str(" · ");
        out.push_str(reason);
    }
    if let (Some(i), Some(d), Some(s)) = (
        snapshot.insertions,
        snapshot.deletions,
        snapshot.substitutions,
    ) {
        out.push_str(&format!(" · +{i}  −{d}  ↔ {s}"));
    }
    out
}

fn reason_label(reason: Reason) -> &'static str {
    match reason {
        Reason::None => "",
        Reason::ModeExcluded => tr("翻译模式不参与"),
        Reason::RemoteTargetUnsupported => tr("远程目标暂不支持"),
        Reason::TargetUnavailable => tr("无法确认目标应用"),
        Reason::SecureInput => tr("安全输入框"),
        Reason::SecurityUnknown => tr("无法确认输入框是否安全"),
        Reason::UnsupportedControl => tr("输入框不支持所需读取能力"),
        Reason::ControlTypeUnsupported => tr("UIA 控件类型不是可识别的文本编辑器"),
        Reason::ControlNotFocusable => tr("UIA 未报告控件可获得键盘焦点"),
        Reason::ControlReadOnly => tr("UIA 将文本控件标为只读"),
        Reason::EditablePatternMissing => tr("缺少可读取的 TextPattern / ValuePattern"),
        Reason::ComboTextPatternMissing => tr("组合框缺少 TextPattern"),
        Reason::DocumentEditabilityUnknown => tr("无法确认文档或光标范围可编辑"),
        Reason::SelectionUnavailable => tr("UIA 没有提供有效的活动光标或选区"),
        Reason::MultipleSelections => tr("UIA 返回多个选区，无法确定输入位置"),
        Reason::PermissionDenied => tr("缺少系统辅助功能权限"),
        Reason::TargetChanged => tr("目标或焦点已改变"),
        Reason::NoValue => tr("输入框未提供所需数据"),
        Reason::TooLarge => tr("局部范围超过读取上限"),
        Reason::ReadTimeout => tr("读取超时或观察器繁忙"),
        Reason::NativeError => tr("系统读取失败"),
        Reason::PreReadUnavailable => tr("未取得可信的注入前快照"),
        Reason::BaselineTransformed => tr("无法用读回内容确认本次输入"),
        Reason::DispatchFailed => tr("输入命令未完整发出"),
        Reason::Interrupted => tr("观察被新录音或取消中断"),
        Reason::FieldCleared => tr("输入框被清空"),
        Reason::RangeAmbiguous => tr("修改范围存在歧义"),
        Reason::NativeWindowChanged => tr("系统文本范围发生变化，无法核对"),
        Reason::BudgetExceeded => tr("超过处理预算"),
        Reason::Timeout => tr("达到观察时限"),
        Reason::SessionCancelled => tr("录音会话已取消"),
        Reason::CompositionActive => tr("输入法正在组词"),
        Reason::FocusLeft => tr("焦点离开目标输入框"),
        Reason::NextRecording => tr("开始下一次录音"),
        Reason::NextInjection => tr("发生下一次文字注入"),
        Reason::ElementDestroyed => tr("目标输入框已销毁"),
    }
}

pub struct View {
    status: Snapshot,
    trace: Option<DebugSnapshot>,
}

impl View {
    fn new() -> Self {
        Self {
            status: diagnostics::snapshot(),
            trace: diagnostics::debug_snapshot(),
        }
    }

    fn refresh(&mut self, cx: &mut Context<Self>) {
        let status = diagnostics::snapshot();
        let trace = diagnostics::debug_snapshot();
        if self.status != status || self.trace != trace {
            self.status = status;
            self.trace = trace;
            cx.notify();
        }
    }
}

// Keep the window readable even for document-sized snapshots. The ellipsis is
// explicit; newlines are shown visibly rather than expanding the window.
fn preview(value: &str, limit: usize) -> String {
    let mut chars = value.chars();
    let mut text: String = chars
        .by_ref()
        .take(limit)
        .map(|c| match c {
            '\n' | '\r' => '↵',
            '\t' => '⇥',
            c => c,
        })
        .collect();
    if chars.next().is_some() {
        text.push('…');
    }
    text
}

fn text_value(value: Option<&str>) -> String {
    match value {
        None => tr("尚未读取").into(),
        Some("") => tr("（空）").into(),
        Some(text) => preview(text, 72),
    }
}

fn edits(before: &str, after: &str) -> String {
    if before == after {
        return tr("未检测到修改").into();
    }
    let a = before.graphemes(true).collect::<Vec<_>>();
    let b = after.graphemes(true).collect::<Vec<_>>();
    let Ok((_, changes)) = diff::align(&a, &b) else {
        return tr("修改过多，无法显示差异").into();
    };
    let count = changes.len();
    let mut rows = changes
        .into_iter()
        .take(3)
        .map(|change| {
            let a = a[change.before].concat();
            let b = b[change.after].concat();
            format!("「{}」 → 「{}」", preview(&a, 36), preview(&b, 36))
        })
        .collect::<Vec<_>>();
    if count > 3 {
        rows.push("…".into());
    }
    rows.join("  ·  ")
}

fn field(label: &str, value: String, cx: &App) -> Div {
    div()
        .flex()
        .flex_col()
        .gap_1()
        .child(
            div()
                .text_size(px(11.))
                .text_color(cx.theme().muted_foreground)
                .child(label.to_owned()),
        )
        .child(
            div()
                .rounded(px(6.))
                .bg(cx.theme().muted)
                .px(px(8.))
                .py(px(4.))
                .overflow_hidden()
                .max_h(px(44.))
                .child(value),
        )
}

impl Render for View {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let trace = self.trace.as_ref();
        let raw = trace.and_then(|t| t.raw.as_deref());
        let original = trace.and_then(|t| t.original.as_deref());
        let tracked = trace.and_then(|t| t.tracked.as_deref());
        let confirmed = trace.and_then(|t| t.confirmed.as_deref());
        let diff = match (original, tracked) {
            (Some(before), Some(after)) => edits(before, after),
            _ => tr("等待观察").into(),
        };
        let state = if self.status.reason == Reason::FieldCleared {
            tr("检测到清空：可能已发送，也可能被手动清空。")
        } else if let Some(issue) = trace.and_then(|t| t.read_issue) {
            reason_label(issue)
        } else if self.status.status == Status::Observing {
            if trace.is_some_and(|t| t.stable) {
                tr("当前修改已稳定")
            } else {
                tr("等待文字稳定")
            }
        } else {
            tr("仅检测观察边界，不读取发送回执。")
        };
        let mut status = description(self.status.clone());
        if let Some(code) = self.status.native_code {
            status.push_str(&format!(" · HRESULT 0x{:08X}", code as u32));
        }
        let timing = self.status.last_observed_ms.map_or_else(
            || self.status.strategy.unwrap_or("—").to_owned(),
            |ms| {
                format!(
                    "{} · {:.2}s",
                    self.status.strategy.unwrap_or("—"),
                    ms as f64 / 1000.
                )
            },
        );
        let theme = cx.theme();
        div().size_full().p_1().child(
            div()
                .size_full()
                .overflow_hidden()
                .rounded(px(12.))
                .border_1()
                .border_color(theme.border)
                .bg(theme.background)
                .text_color(theme.foreground)
                .p_3()
                .flex()
                .flex_col()
                .gap_2()
                .text_size(px(13.))
                .line_height(px(18.))
                .child(
                    div()
                        .font_weight(FontWeight::SEMIBOLD)
                        .text_size(px(16.))
                        .child(tr("纠错识别调试")),
                )
                .child(div().text_color(theme.primary).child(status))
                .child(div().text_size(px(11.)).child(state))
                .child(
                    div()
                        .text_size(px(11.))
                        .text_color(theme.muted_foreground)
                        .child(timing),
                )
                .child(field(tr("读取到的输入框文本（局部）"), text_value(raw), cx))
                .child(field(tr("原始注入文本"), text_value(original), cx))
                .child(field(tr("当前追踪范围"), text_value(tracked), cx))
                .child(field(tr("检测到的净修改"), diff, cx))
                .child(field(tr("最后稳定确认的文本"), text_value(confirmed), cx))
                .child(
                    div()
                        .text_size(px(11.))
                        .text_color(theme.muted_foreground)
                        .child(tr("仅本机临时显示 · 文本可能截断 · 在纠错记忆页关闭")),
                ),
        )
    }
}

impl Lab {
    pub fn toggle_correction_debug(&mut self, cx: &mut App) {
        self.correction_debug_request += 1;
        let request = self.correction_debug_request;
        if diagnostics::debug_enabled() {
            diagnostics::set_debug_enabled(false);
            if let Some(handle) = self.correction_debug.take() {
                let _ = handle.update(cx, |_, w, _| w.remove_window());
            }
            self.shell.update(cx, |_, cx| cx.notify());
            return;
        }

        diagnostics::set_debug_enabled(true);
        self.shell.update(cx, |_, cx| cx.notify());
        let tx = self.bus.clone();
        let opening = cx.open_window(
            WindowOptions {
                window_bounds: Some(WindowBounds::Windowed(Bounds::centered(
                    None,
                    size(px(WIDTH), px(HEIGHT)),
                    cx,
                ))),
                titlebar: None,
                focus: false,
                show: false,
                kind: WindowKind::PopUp,
                is_movable: false,
                is_resizable: false,
                is_minimizable: false,
                window_background: WindowBackgroundAppearance::Transparent,
                ..Default::default()
            },
            |_, cx| cx.new(|_| View::new()),
        );
        cx.spawn(async move |cx| {
            let result = match opening.await {
                Ok(handle) => match show(handle, cx) {
                    Ok(()) => Ok(handle),
                    Err(error) => {
                        let _ = handle.update(cx, |_, w, _| w.remove_window());
                        Err(error.to_string())
                    }
                },
                Err(error) => Err(error.to_string()),
            };
            let handle = result.as_ref().ok().copied();
            let _ = tx.try_send(Event::CorrectionDebugOpened(request, result));
            let Some(handle) = handle else { return };
            loop {
                cx.background_executor()
                    .timer(Duration::from_millis(250))
                    .await;
                if handle.update(cx, |v, _, cx| v.refresh(cx)).is_err() {
                    break;
                }
            }
        })
        .detach();
    }

    pub fn correction_debug_opened(
        &mut self,
        request: u64,
        result: Result<WindowHandle<View>, String>,
        cx: &mut App,
    ) {
        if request != self.correction_debug_request || !diagnostics::debug_enabled() {
            if let Ok(handle) = result {
                let _ = handle.update(cx, |_, w, _| w.remove_window());
            }
            return;
        }
        match result {
            Ok(handle) => self.correction_debug = Some(handle),
            Err(error) => {
                diagnostics::set_debug_enabled(false);
                log::warn!("Failed to open correction debug window: {error}");
                self.status(tr("无法打开纠错调试悬浮窗"), cx);
            }
        }
        self.shell.update(cx, |_, cx| cx.notify());
    }
}

#[cfg(windows)]
fn show(handle: WindowHandle<View>, cx: &mut gpui_kit::AsyncApp) -> anyhow::Result<()> {
    use crate::platform::windows::{extract_hwnd, show_correction_debug};
    let hwnd = handle
        .update(cx, |_, w, _| extract_hwnd(w))?
        .ok_or_else(|| anyhow::anyhow!("Missing debug window handle"))?;
    show_correction_debug(hwnd)
}

#[cfg(target_os = "macos")]
fn show(handle: WindowHandle<View>, cx: &mut gpui_kit::AsyncApp) -> anyhow::Result<()> {
    use crate::platform::macos::{configure_hud_panel, extract_ns_window};
    use objc2::MainThreadMarker;
    use objc2_app_kit::NSScreen;
    use objc2_foundation::NSPoint;

    let panel = handle
        .update(cx, |_, w, _| extract_ns_window(w))?
        .ok_or_else(|| anyhow::anyhow!("Missing debug window handle"))?;
    configure_hud_panel(panel.clone());
    let screen = panel
        .screen()
        .or_else(|| {
            NSScreen::screens(MainThreadMarker::new().unwrap())
                .iter()
                .next()
        })
        .ok_or_else(|| anyhow::anyhow!("No display"))?;
    let area = screen.visibleFrame();
    panel.setFrameTopLeftPoint(NSPoint::new(
        (area.origin.x + area.size.width - f64::from(WIDTH) - 16.).max(area.origin.x),
        area.origin.y + area.size.height - 16.,
    ));
    panel.orderFrontRegardless();
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn composition_wait_and_terminal_skip_have_distinct_statuses() {
        let mut snapshot = diagnostics::snapshot();
        snapshot.reason = Reason::CompositionActive;
        snapshot.status = Status::Verifying;
        assert_eq!(description(snapshot.clone()), tr("正在等待输入法组词结束…"));
        snapshot.status = Status::Skipped;
        assert_eq!(
            description(snapshot),
            tr("本次未观察：组词等待超时，请重新听写。")
        );
    }

    #[test]
    fn debug_text_shows_unicode_replacements_and_bounds_long_values() {
        assert_eq!(edits("去上嗨", "去上海"), "「嗨」 → 「海」");
        assert_eq!(preview("雪\n猫", 2), "雪↵…");
        assert_eq!(preview("雪猫", 2), "雪猫");
    }
}
