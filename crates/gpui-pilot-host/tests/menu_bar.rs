//! A kit `AppMenuBar` takes the keyboard on a lone Alt. The pilot presses Alt around a modified
//! click, scroll or drag, which must leave the focus where it was.

mod common;

use std::time::Duration;

use common::with_platform;
use gpui_kit::base::Root;
use gpui_kit::component::{GlobalState, menu::AppMenuBar};
use gpui_kit::prelude::*;
use gpui_kit::{
    AnyWindowHandle, AsyncApp, Context, Entity, FocusHandle, Menu, MenuItem, Window, WindowOptions,
    div, px,
};
use gpui_pilot_host::{Pilot, settle};
use gpui_pilot_protocol::{Modifier, MouseButton, Outcome, Request, Target};

gpui_kit::actions!(menu_bar_test, [Open]);

struct BarHost {
    bar: Entity<AppMenuBar>,
    content: FocusHandle,
}

impl Render for BarHost {
    fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
        div()
            .size_full()
            .child(
                div()
                    .id("content")
                    .track_focus(&self.content)
                    .w_full()
                    .h(px(200.)),
            )
            .child(self.bar.clone())
    }
}

const IN_CONTENT: Target = Target::Point { x: 100., y: 100. };

fn alt_click() -> Request {
    Request::Click {
        target: IN_CONTENT,
        button: MouseButton::Left,
        count: 1,
        modifiers: vec![Modifier::Alt],
        timeout_ms: 1000,
        settle_ms: 1000,
    }
}

fn alt_scroll() -> Request {
    Request::Scroll {
        target: IN_CONTENT,
        dx: 0.,
        dy: 40.,
        modifiers: vec![Modifier::Alt],
        wheel: None,
        timeout_ms: 1000,
        settle_ms: 1000,
    }
}

fn alt_drag() -> Request {
    Request::Drag {
        from: IN_CONTENT,
        to: Target::Point { x: 160., y: 140. },
        steps: 5,
        button: MouseButton::Left,
        modifiers: vec![Modifier::Alt],
        hold: false,
        timeout_ms: 1000,
        settle_ms: 1000,
    }
}

fn lone_alt() -> Request {
    Request::Key {
        keys: "alt".into(),
        settle_ms: 1000,
        phase: None,
    }
}

/// Sends `request` to a window whose content has the focus, and says whether it still has it.
fn content_keeps_focus(request: Request) -> bool {
    with_platform(|platform, mut cx: AsyncApp| async move {
        let content = cx.update(|cx| {
            pilot_demo::init(cx);
            let file = Menu::new("File").items([MenuItem::action("Open", Open)]);
            GlobalState::global_mut(cx).set_app_menus(vec![file.owned()]);
            cx.focus_handle()
        });
        let opened = cx.update(|cx| {
            let content = content.clone();
            cx.open_window(WindowOptions::default(), move |window, cx| {
                content.focus(window, cx);
                let bar = AppMenuBar::new(cx);
                let host = cx.new(|_| BarHost { bar, content });
                cx.new(|cx| Root::new(host, window, cx))
            })
        });
        let window: AnyWindowHandle = opened.await.expect("open the window").into();
        let pilot_window = platform.main_window().expect("the window is open");
        settle(&platform, &pilot_window, &cx, Duration::from_secs(2)).await;

        let reply = Pilot::new(platform.clone()).handle(request, &mut cx).await;
        assert!(matches!(reply, Outcome::Ok(_)), "{reply:?}");
        cx.update_window(window, |_, window, _| content.is_focused(window))
            .expect("the window is open")
    })
}

#[test]
fn an_alt_click_leaves_the_menu_bar_alone() {
    assert!(content_keeps_focus(alt_click()));
}

#[test]
fn an_alt_scroll_leaves_the_menu_bar_alone() {
    assert!(content_keeps_focus(alt_scroll()));
}

#[test]
fn an_alt_drag_leaves_the_menu_bar_alone() {
    assert!(content_keeps_focus(alt_drag()));
}

#[test]
fn a_lone_alt_moves_the_focus_to_the_menu_bar() {
    assert!(!content_keeps_focus(lone_alt()));
}
