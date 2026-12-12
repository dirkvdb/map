use std::path::{Path, PathBuf};

use gpui_kit::component::{
    ActiveTheme, Disableable, WindowExt,
    button::{Button, ButtonVariants},
    dialog::{Cancel, Confirm, DialogFooter},
    input::{Input, InputEvent, InputState},
};
use gpui_kit::{
    App, AppContext, Context, Entity, ExternalPaths, Focusable, InteractiveElement, IntoElement, ParentElement, PathPromptOptions, Render, SharedString,
    StatefulInteractiveElement, Styled, Subscription, Task, TestSupportExt, WeakEntity, Window, div,
};

use super::{RasterPanel, RasterSource};

struct DiffDialog {
    inputs: [Entity<InputState>; 2],
    panel: WeakEntity<RasterPanel>,
    error: Option<SharedString>,
    work: Option<Task<()>>,
    _subscriptions: [Subscription; 2],
}

pub(super) fn open(panel: WeakEntity<RasterPanel>, window: &mut Window, cx: &mut App) {
    let form = cx.new(|cx| {
        let inputs = std::array::from_fn(|_| cx.new(|cx| InputState::new(window, cx).placeholder("Enter a path or drop a raster")));
        let subscriptions = inputs.each_ref().map(|input| {
            cx.subscribe_in(input, window, |form: &mut DiffDialog, _, event, window, cx| match event {
                InputEvent::PressEnter { .. } => window.dispatch_action(Box::new(Confirm { secondary: false }), cx),
                InputEvent::Change => {
                    form.error = None;
                    cx.notify();
                }
                _ => {}
            })
        });
        DiffDialog {
            inputs,
            panel,
            error: None,
            work: None,
            _subscriptions: subscriptions,
        }
    });
    let first = form.read(cx).inputs[0].clone();
    window.open_dialog(cx, move |dialog, _, cx| {
        let submit = form.clone();
        let cancel = form.clone();
        dialog
            .title("Raster diff")
            .w_128()
            .max_w_full()
            .overlay_closable(false)
            .child(form.clone())
            .footer(
                DialogFooter::new()
                    .child(
                        Button::new("diff-cancel")
                            .label("Cancel")
                            .on_click(|_, window, cx| window.dispatch_action(Box::new(Cancel), cx)),
                    )
                    .child(
                        Button::new("diff-compare")
                            .primary()
                            .label("Compare")
                            .disabled(form.read(cx).work.is_some())
                            .on_click(|_, window, cx| window.dispatch_action(Box::new(Confirm { secondary: false }), cx)),
                    ),
            )
            .on_cancel(move |_, _, cx| {
                cancel.update(cx, |form, _| form.work = None);
                true
            })
            .on_ok(move |_, window, cx| {
                submit.update(cx, |form, cx| form.compare(window, cx));
                false
            })
    });
    window.defer(cx, move |window, cx| first.focus_handle(cx).focus(window, cx));
}

impl DiffDialog {
    fn set_path(&mut self, index: usize, path: &Path, window: &mut Window, cx: &mut Context<Self>) {
        self.inputs[index].update(cx, |input, cx| input.set_value(path.to_string_lossy().into_owned(), window, cx));
        self.error = None;
        cx.notify();
    }

    fn drop_paths(&mut self, index: usize, paths: &ExternalPaths, window: &mut Window, cx: &mut Context<Self>) {
        cx.stop_propagation();
        if self.work.is_some() {
            return;
        }
        match paths.0.as_slice() {
            [path] => self.set_path(index, path, window, cx),
            [first, second] => {
                self.set_path(0, first, window, cx);
                self.set_path(1, second, window, cx);
            }
            _ => {
                self.error = Some("Drop one raster on a field or two rasters together.".into());
                cx.notify();
            }
        }
    }

    fn browse(&mut self, index: usize, window: &mut Window, cx: &mut Context<Self>) {
        let picker = cx.prompt_for_paths(PathPromptOptions {
            files: true,
            directories: false,
            multiple: false,
            prompt: Some("Select raster".into()),
        });
        cx.spawn_in(window, async move |this, cx| {
            let result = match picker.await {
                Ok(Ok(paths)) => Ok(paths.and_then(|paths| paths.into_iter().next())),
                _ => Err("Couldn’t open the file picker. Enter the path instead."),
            };
            let _ = this.update_in(cx, |form, window, cx| {
                match result {
                    Ok(Some(path)) => form.set_path(index, &path, window, cx),
                    Ok(None) => return,
                    Err(error) => form.error = Some(error.into()),
                }
                form.inputs[index].focus_handle(cx).focus(window, cx);
                cx.notify();
            });
        })
        .detach();
    }

    fn compare(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.work.is_some() {
            return;
        }
        let paths = self.inputs.each_ref().map(|input| PathBuf::from(input.read(cx).value().trim()));
        if let Some(index) = paths.iter().position(|path| path.as_os_str().is_empty()) {
            self.error = Some("Choose both rasters to compare them.".into());
            self.inputs[index].focus_handle(cx).focus(window, cx);
            cx.notify();
            return;
        }
        self.error = None;
        let work = cx.background_spawn(async move { RasterSource::open_diff(&paths[0], &paths[1]) });
        self.work = Some(cx.spawn_in(window, async move |this, cx| {
            let result = work.await;
            let _ = this.update_in(cx, |form, window, cx| form.finish(result, window, cx));
        }));
        cx.notify();
    }

    fn finish(&mut self, result: anyhow::Result<Vec<std::sync::Arc<RasterSource>>>, window: &mut Window, cx: &mut Context<Self>) {
        self.work = None;
        match result {
            Ok(sources) => {
                window.close_dialog(cx);
                let _ = self.panel.update(cx, |panel, cx| {
                    panel.install_diff(sources, window, cx);
                    panel.focus.focus(window, cx);
                });
            }
            Err(error) => self.error = Some(format!("Couldn’t compare rasters: {error:#}").into()),
        }
        cx.notify();
    }

    fn row(&self, index: usize, cx: &mut Context<Self>) -> impl IntoElement + use<> {
        let (label, field, browse) = [
            ("First raster", "diff-first", "browse-first"),
            ("Raster to subtract", "diff-second", "browse-second"),
        ][index];
        div()
            .flex()
            .flex_col()
            .gap_1()
            .mx_neg_2()
            .my_neg_1()
            .p_2()
            .rounded_lg()
            .drag_over::<ExternalPaths>(|style, _, _, cx| style.bg(cx.theme().accent))
            .on_drop(cx.listener(move |form, paths, window, cx| form.drop_paths(index, paths, window, cx)))
            .child(label)
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap_2()
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .child(Input::new(&self.inputs[index]).id(field).aria_label(label).disabled(self.work.is_some())),
                    )
                    .child(
                        Button::new(browse)
                            .label("Browse…")
                            .accessibility_label(format!("Browse: {label}"))
                            .disabled(self.work.is_some())
                            .on_click(cx.listener(move |form, _, window, cx| form.browse(index, window, cx))),
                    ),
            )
    }
}

impl Render for DiffDialog {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        div()
            .flex()
            .flex_col()
            .gap_3()
            .text_sm()
            .on_drop(cx.listener(|form, paths, window, cx| {
                let index = usize::from(!form.inputs[0].read(cx).value().is_empty());
                form.drop_paths(index, paths, window, cx);
            }))
            .child(
                div()
                    .text_color(cx.theme().muted_foreground)
                    .child("The result is the first raster minus the second. Drop two rasters here or choose them individually. Bands are paired by number; a single band stays fixed."),
            )
            .child(self.row(0, cx))
            .child(self.row(1, cx))
            .children(self.error.as_ref().map(|error| {
                div()
                    .id("diff-error")
                    .test_support()
                    .aria_label(error.clone())
                    .text_color(cx.theme().danger)
                    .child(error.clone())
            }))
            .children(
                self.work
                    .as_ref()
                    .map(|_| div().text_color(cx.theme().muted_foreground).child("Opening rasters…")),
            )
    }
}
