#![cfg_attr(target_os = "windows", windows_subsystem = "windows")]

#[cfg(target_os = "windows")]
mod app {
    use nsh_core::{
        Color, WindowsBackdrop,
        desktop::{WindowAttributes, WindowFrame, WindowFrameStyle, WindowLevel, WindowPosition},
        element::desktop,
        geometry::point,
        prelude::*,
    };
    use serde::Deserialize;
    use std::time::Duration;

    const WIDTH: f32 = 420.0;
    const COMPACT_HEIGHT: f32 = 76.0;
    const EXPANDED_HEIGHT: f32 = 600.0;

    #[derive(Clone, Debug, Default, PartialEq, Deserialize)]
    #[serde(default)]
    struct Action {
        doi: Option<String>,
        publisher: Option<String>,
        scope: Option<String>,
        channel: Option<String>,
        url: Option<String>,
        instructions: Option<String>,
        state: Option<String>,
        reason: Option<String>,
        paper_key: Option<String>,
    }

    #[derive(Clone, Debug, Default, PartialEq, Deserialize)]
    #[serde(default)]
    struct Progress {
        total: usize,
        completed: usize,
        ready: usize,
        running: usize,
        manual: usize,
        failed: usize,
        not_entitled: usize,
        active: bool,
    }

    #[derive(Clone, Debug, Default, PartialEq, Deserialize)]
    #[serde(default)]
    struct Recent {
        paper: Option<String>,
        doi: Option<String>,
        state: Option<String>,
        message: Option<String>,
    }

    #[derive(Clone, Debug, Default, PartialEq, Deserialize)]
    #[serde(default)]
    struct WidgetState {
        active: bool,
        action: Action,
        title: Option<String>,
        progress: Progress,
        waiting_count: usize,
        recent: Vec<Recent>,
    }

    fn top_right() -> (f32, f32) {
        let displays = desktop::displays();
        let display = displays
            .iter()
            .find(|d| d.primary)
            .or_else(|| displays.first());
        match display {
            Some(d) => {
                let b = d.visible_bounds;
                (
                    b.origin.x.0 + b.size.width.0 - WIDTH - 12.0,
                    b.origin.y.0 + 12.0,
                )
            }
            None => (100.0, 24.0),
        }
    }

    fn resize_to(win: &desktop::WindowRef, x: f32, y: f32, height: f32) {
        // Always send an explicit position: NSH on Windows re-centers a
        // window when x/y are omitted, which made the widget drift.
        win.set_bounds(WindowFrame {
            x: Some(px(x)),
            y: Some(px(y)),
            width: Some(px(WIDTH)),
            height: Some(px(height)),
            animated: None,
        });
    }

    fn source_of(s: &WidgetState) -> String {
        let mut parts: Vec<String> = Vec::new();
        if let Some(p) = s
            .action
            .publisher
            .as_deref()
            .map(str::trim)
            .filter(|v| !v.is_empty())
        {
            parts.push(p.to_owned());
        }
        if let Some(scope) = s
            .action
            .scope
            .as_deref()
            .map(str::trim)
            .filter(|v| !v.is_empty())
        {
            let clean = scope.rsplit(':').next().unwrap_or(scope).trim();
            if !clean.is_empty() && !parts.iter().any(|p| p.eq_ignore_ascii_case(clean)) {
                parts.push(clean.to_owned());
            }
        }
        parts.join(" · ")
    }

    fn action_step(s: &WidgetState) -> String {
        match s.action.channel.as_deref().unwrap_or("") {
            "challenge" => "完成一次人机验证".to_owned(),
            "webvpn" => "登录学校 WebVPN".to_owned(),
            _ => "登录机构账号".to_owned(),
        }
    }

    fn action_hint(s: &WidgetState) -> String {
        if s.action.state.as_deref() == Some("in_progress") {
            "完成后会自动下载并校验，无需手动继续。".to_owned()
        } else {
            "页面提示无权限时直接关闭即可，无需重复登录。".to_owned()
        }
    }

    fn title_of(s: &WidgetState) -> String {
        if let Some(t) = s.title.as_ref().filter(|t| !t.is_empty()) {
            return t.clone();
        }
        if let Some(doi) = s.action.doi.as_ref() {
            return format!("DOI: {doi}");
        }
        if let Some(key) = s.action.paper_key.as_ref() {
            return key.clone();
        }
        "正在加载下载状态…".to_owned()
    }

    fn status_of(s: &WidgetState) -> (&'static str, u32) {
        if !s.active {
            return ("已完成 / 已结束", 0x5f_d3_9a_ff);
        }
        if s.action.state.as_deref() == Some("in_progress") {
            return ("等待你操作", 0xff_b8_4d_ff);
        }
        if s.progress.manual > 0 {
            return ("需要人工介入", 0xff_b8_4d_ff);
        }
        if s.progress.running > 0 || s.progress.active {
            return ("自动下载中", 0x6e_a8_ff_ff);
        }
        if s.progress.failed > 0 {
            return ("部分失败", 0xff_b8_4d_ff);
        }
        ("已完成", 0x5f_d3_9a_ff)
    }

    #[component]
    pub fn Widget() -> impl IntoElement {
        let state = signal(WidgetState::default());
        let expanded = signal(false);
        let expanded_up = signal(false);
        let pinned = signal(false);
        let (x, y) = top_right();

        let state_url = std::env::var("PAPERFORGE_STATE_URL").unwrap_or_default();
        spawn(async move {
            loop {
                if !state_url.is_empty()
                    && let Ok(response) = fetch(state_url.clone()).await
                    && response.ok()
                    && let Ok(next) = serde_json::from_str::<WidgetState>(&response.text())
                {
                    state.set(next);
                }
                timer(Duration::from_millis(700)).await;
            }
        });

        let mut attrs = WindowAttributes::default();
        attrs.transparent = Some(true);
        attrs.frame = Some(WindowFrameStyle::None);
        attrs.taskbar = Some(false);
        attrs.resizable = Some(false);
        attrs.movable = Some(true);
        attrs.level = Some(WindowLevel::Floating);
        attrs.shadow = Some(true);
        // The companion widget must never steal keyboard focus from the
        // browser window the user is verifying/logging into.
        attrs.focusable = Some(false);
        attrs.activate = Some(false);

        let content = move || {
            let win = desktop::current_window();
            let expand = {
                let win = win.clone();
                move |_: &MouseEvent| {
                    if !expanded.get() {
                        expanded.set(true);
                        let fallback_state = win.state();
                        let from_h = fallback_state
                            .as_ref()
                            .map(|st| st.bounds.size.height.0)
                            .unwrap_or(COMPACT_HEIGHT);
                        let cur_x = fallback_state
                            .as_ref()
                            .map(|st| st.bounds.origin.x.0)
                            .unwrap_or(x);
                        let cur_top = fallback_state
                            .as_ref()
                            .map(|st| st.bounds.origin.y.0)
                            .unwrap_or(y);
                        let cur_bottom = cur_top + from_h;
                        let mut opened_up = false;
                        let mut top_y = cur_top;
                        if let Some(st) = fallback_state {
                            let visible =
                                st.display
                                    .and_then(desktop::display)
                                    .map(|d| {
                                        let b = d.visible_bounds;
                                        (b.origin.y.0, b.origin.y.0 + b.size.height.0)
                                    })
                                    .or_else(|| {
                                        desktop::displays().into_iter().find(|d| d.primary).map(
                                            |d| {
                                                let b = d.visible_bounds;
                                                (b.origin.y.0, b.origin.y.0 + b.size.height.0)
                                            },
                                        )
                                    });
                            if let Some((top, bottom)) = visible {
                                let grow = (EXPANDED_HEIGHT - from_h).max(0.0);
                                if cur_bottom + grow > bottom - 8.0
                                    && cur_bottom - EXPANDED_HEIGHT >= top + 8.0
                                {
                                    opened_up = true;
                                    top_y = cur_bottom - EXPANDED_HEIGHT;
                                }
                            }
                        }
                        expanded_up.set(opened_up);
                        resize_to(&win, cur_x, top_y, EXPANDED_HEIGHT);
                    }
                }
            };
            let collapse = {
                let win = win.clone();
                move |_: &MouseEvent| {
                    if !pinned.get() && expanded.get() {
                        expanded.set(false);
                        let up = expanded_up.get();
                        let Some(st) = win.state() else {
                            expanded_up.set(false);
                            return;
                        };
                        let cur_x = st.bounds.origin.x.0;
                        let current_top = st.bounds.origin.y.0;
                        let bottom = current_top + st.bounds.size.height.0;
                        let y = if up {
                            bottom - COMPACT_HEIGHT
                        } else {
                            current_top
                        };
                        resize_to(&win, cur_x, y, COMPACT_HEIGHT);
                        expanded_up.set(false);
                    }
                }
            };
            let toggle_pin = move || {
                pinned.set(!pinned.get());
            };

            let status = move || status_of(&state.get());
            let status_label = move || status().0.to_owned();
            let status_color = move || Color(status().1);
            let status_dot = status_color;
            let title = move || title_of(&state.get());
            let total = move || state.get().progress.total;
            let done = move || {
                let p = state.get().progress;
                p.completed
                    .max(p.ready + p.failed + p.not_entitled)
                    .min(p.total)
            };
            let fill_width = move || {
                let t = total();
                if t == 0 {
                    px(0.0)
                } else {
                    px(((done() as f32 / t as f32) * 300.0).clamp(0.0, 300.0))
                }
            };
            let fill_color = move || {
                if !state.get().active || (status().0 == "已完成") {
                    Color(0x5f_d3_9a_ff)
                } else if status().0 == "需要人工介入" || status().0 == "等待你操作" {
                    Color(0xff_b8_4d_ff)
                } else {
                    Color(0x6e_a8_ff_ff)
                }
            };

            let compact = view()
                .h(px(COMPACT_HEIGHT))
                .flex_shrink_0()
                .flex_row()
                .items_center()
                .gap(px(10.0))
                .px(px(14.0))
                .window_drag(true)
                .child(
                    view()
                        .w(px(20.0))
                        .h(px(48.0))
                        .flex_col()
                        .items_center()
                        .justify_center()
                        .window_drag(true)
                        .child(
                            view()
                                .w(px(6.0))
                                .h(px(34.0))
                                .rounded(px(3.0))
                                .bg(Color(0xff_ff_ff_26))
                                .window_drag(true),
                        ),
                )
                .child(
                    view()
                        .w(px(9.0))
                        .h(px(9.0))
                        .rounded_full()
                        .bg(status_dot)
                        .flex_shrink_0(),
                )
                .child(
                    view()
                        .flex_1()
                        .min_w(px(0.0))
                        .flex_col()
                        .child(
                            view()
                                .flex_row()
                                .items_center()
                                .gap(px(7.0))
                                .child(
                                    text("PaperForge")
                                        .text_xs()
                                        .font_weight(FontWeight::BOLD)
                                        .text_color(Color(0xf5_f7_fa_ff)),
                                )
                                .child(text(status_label).text_xs().text_color(status_color))
                                .child(
                                    view().flex_1().child(
                                        text(move || {
                                            let t = total();
                                            if t == 0 {
                                                "— / —".to_owned()
                                            } else {
                                                format!("{} / {}", done(), t)
                                            }
                                        })
                                        .text_xs()
                                        .text_color(Color(0xeb_f0_fa_aa)),
                                    ),
                                ),
                        )
                        .child(
                            text(title)
                                .text_xs()
                                .text_color(Color(0xeb_f0_fa_aa))
                                .number_of_lines(1),
                        )
                        .child(
                            view()
                                .w(px(300.0))
                                .h(px(4.0))
                                .mt(px(5.0))
                                .rounded_full()
                                .overflow_hidden()
                                .bg(Color(0xff_ff_ff_26))
                                .child(
                                    view()
                                        .h(px(4.0))
                                        .w(fill_width)
                                        .rounded_full()
                                        .bg(fill_color),
                                ),
                        ),
                )
                .child(
                    view()
                        .px(px(9.0))
                        .py(px(5.0))
                        .rounded(px(8.0))
                        .border_1()
                        .cursor_pointer()
                        .window_drag(false)
                        .on_press(toggle_pin)
                        .border_color(move || {
                            if pinned.get() {
                                Color(0xff_b8_4d_66)
                            } else {
                                Color(0xff_ff_ff_26)
                            }
                        })
                        .bg(move || {
                            if pinned.get() {
                                Color(0xff_b8_4d_26)
                            } else {
                                Color(0xff_ff_ff_14)
                            }
                        })
                        .child(
                            text(move || if pinned.get() { "已固定" } else { "固定" }.to_owned())
                                .text_xs()
                                .text_color(move || {
                                    if pinned.get() {
                                        Color(0xff_d5_8f_ff)
                                    } else {
                                        Color(0xeb_f0_ea_aa)
                                    }
                                }),
                        ),
                );

            let detail = view()
                .h(move || {
                    if expanded.get() {
                        px(EXPANDED_HEIGHT - COMPACT_HEIGHT)
                    } else {
                        px(0.0)
                    }
                })
                .overflow_hidden()
                .flex_col()
                .gap(px(8.0))
                .px(px(14.0))
                .pb(px(14.0))
                .child(
                    text("这篇文献")
                        .text_xs()
                        .font_weight(FontWeight::SEMIBOLD)
                        .text_color(Color(0xeb_f0_fa_88)),
                )
                .child(
                    view()
                        .p(px(11.0))
                        .rounded(px(12.0))
                        .border_1()
                        .border_color(Color(0xff_ff_ff_1a))
                        .bg(Color(0xff_ff_ff_0d))
                        .flex_col()
                        .gap(px(4.0))
                        .child(
                            text(move || title_of(&state.get()))
                                .text_sm()
                                .font_weight(FontWeight::SEMIBOLD)
                                .text_color(Color(0xf5_f7_fa_ff))
                                .number_of_lines(2),
                        )
                        .child(
                            text(move || {
                                state
                                    .get()
                                    .action
                                    .doi
                                    .map(|d| format!("DOI: {d}"))
                                    .unwrap_or_default()
                            })
                            .text_xs()
                            .text_color(Color(0xeb_f0_fa_99)),
                        )
                        .child(
                            text(move || source_of(&state.get()))
                                .text_xs()
                                .text_color(Color(0xeb_f0_fa_77)),
                        )
                        .child(
                            view()
                                .mt(px(6.0))
                                .p(px(9.0))
                                .rounded(px(9.0))
                                .bg(Color(0xff_b8_4d_18))
                                .flex_col()
                                .gap(px(3.0))
                                .child(
                                    view()
                                        .flex_row()
                                        .items_center()
                                        .gap(px(6.0))
                                        .child(
                                            text("需要你做")
                                                .text_xs()
                                                .text_color(Color(0xeb_f0_fa_99)),
                                        )
                                        .child(
                                            text(move || action_step(&state.get()))
                                                .text_sm()
                                                .font_weight(FontWeight::SEMIBOLD)
                                                .text_color(Color(0xff_d5_8f_ff)),
                                        ),
                                )
                                .child(
                                    text(move || action_hint(&state.get()))
                                        .text_xs()
                                        .text_color(Color(0xeb_f0_fa_aa)),
                                ),
                        ),
                )
                .child(
                    text("当前批次进度")
                        .text_xs()
                        .font_weight(FontWeight::SEMIBOLD)
                        .text_color(Color(0xeb_f0_fa_88)),
                )
                .child(
                    view()
                        .p(px(11.0))
                        .rounded(px(12.0))
                        .border_1()
                        .border_color(Color(0xff_ff_ff_1a))
                        .bg(Color(0xff_ff_ff_0d))
                        .flex_col()
                        .gap(px(6.0))
                        .child(
                            text(move || {
                                let s = state.get();
                                let p = s.progress;
                                if p.total == 0 {
                                    "等待批次状态…".to_owned()
                                } else {
                                    format!(
                                        "已完成 {} / {}{}",
                                        done(),
                                        p.total,
                                        if p.manual > 0 {
                                            format!("，{} 篇需要人工介入", p.manual)
                                        } else {
                                            String::new()
                                        }
                                    )
                                }
                            })
                            .text_xs()
                            .text_color(Color(0xeb_f0_fa_aa)),
                        )
                        .child(
                            view()
                                .flex_row()
                                .gap(px(6.0))
                                .child(stat_box("已下载", move || state.get().progress.ready))
                                .child(stat_box("处理中", move || state.get().progress.running))
                                .child(stat_box("待人工", move || state.get().progress.manual))
                                .child(stat_box("失败/无权限", move || {
                                    let p = state.get().progress;
                                    p.failed + p.not_entitled
                                })),
                        ),
                )
                .child(
                    text(move || {
                        let s = state.get();
                        if s.waiting_count > 0 {
                            format!("同一范围内还有 {} 篇文献在等待这次解锁", s.waiting_count)
                        } else {
                            String::new()
                        }
                    })
                    .text_xs()
                    .text_color(Color(0xff_d5_8f_ff)),
                )
                .child(
                    text(move || {
                        let s = state.get();
                        if s.active {
                            String::new()
                        } else {
                            "该人工步骤已完成或已结束。若登录成功，后续下载会在后台继续，可关闭此窗口。".to_owned()
                        }
                    })
                    .text_xs()
                    .text_color(Color(0xff_5f_d3_9a)),
                );

            view()
                .flex_1()
                .flex_col()
                .rounded(px(16.0))
                .overflow_hidden()
                .border_1()
                .border_color(Color(0xff_ff_ff_2e))
                .bg(Color(0x1e_1e_2e_d8))
                .windows_backdrop(|| Some(WindowsBackdrop::default()))
                .on_mouse_enter(expand)
                .on_mouse_leave(collapse)
                .child(compact)
                .child(detail)
        };

        desktop::window()
            .id("main")
            .title("PaperForge · 需要你完成一步操作")
            .default_size(size(px(WIDTH), px(COMPACT_HEIGHT)))
            .default_position(WindowPosition::At(point(px(x), px(y))))
            .attributes(attrs)
            .content(content)
    }

    fn stat_box(label: &'static str, value: impl Fn() -> usize + 'static) -> impl IntoElement {
        view()
            .flex_1()
            .py(px(6.0))
            .rounded(px(8.0))
            .bg(Color(0xff_ff_ff_0d))
            .items_center()
            .child(
                text(move || value().to_string())
                    .text_sm()
                    .font_weight(FontWeight::BOLD)
                    .text_color(Color(0xf5_f7_fa_ff)),
            )
            .child(text(label).text_xs().text_color(Color(0xeb_f0_fa_77)))
    }
}

#[cfg(target_os = "windows")]
fn main() -> std::process::ExitCode {
    use nsh_platform_windows::{AppOptions, AppSource, Root, run_app};
    run_app(
        AppSource::Rust(Root::of::<app::Widget>()),
        AppOptions {
            title: "PaperForge".to_owned(),
            ..Default::default()
        },
    )
}

#[cfg(not(target_os = "windows"))]
fn main() {}
