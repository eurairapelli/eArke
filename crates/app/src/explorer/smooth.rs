//! Optional smooth scrolling for the file list (#1070): the mouse wheel glides the rows instead
//! of jumping a notch. Off by default, and precise touchpad scrolling keeps its native path.

use std::time::Duration;

use gpui::{Context, Pixels, Point, Task, UniformListScrollHandle, point, px};

use super::Explorer;

/// Where the list is heading, and the task stepping it there.
pub(super) struct SmoothScroll {
    target: Pixels,
    running: bool,
    /// Kept so the glide is cancelled with the view; the task ends by itself.
    task: Option<Task<()>>,
}

impl SmoothScroll {
    pub(super) const fn new() -> Self {
        Self {
            target: px(0.),
            running: false,
            task: None,
        }
    }
}

impl Explorer {
    /// A mouse wheel notch over the list: start or retarget the glide. Returns whether the event
    /// was taken (the native, instant scroll isn't run).
    pub(super) fn on_smooth_scroll(
        &mut self,
        position: Point<Pixels>,
        delta: Pixels,
        cx: &mut Context<Self>,
    ) -> bool {
        if !self.display.smooth_scroll || delta == px(0.) {
            return false;
        }
        // The preview pane and the split's other side keep their own scrolling.
        if !self
            .list_scroll_handle()
            .0
            .borrow()
            .base_handle
            .bounds()
            .contains(&position)
        {
            return false;
        }
        let (current, max) = self.list_scroll_offset();
        let target = px((f32::from(current) + f32::from(delta)).clamp(-f32::from(max), 0.));
        self.smooth.target = target;
        if self.smooth.running {
            return true;
        }
        self.smooth.running = true;
        self.smooth.task = Some(cx.spawn(async move |this, cx| {
            loop {
                cx.background_executor()
                    .timer(Duration::from_millis(16))
                    .await;
                let done = this
                    .update(cx, |this, cx| {
                        let done = this.step_smooth_scroll();
                        if done {
                            this.smooth.running = false;
                        }
                        cx.notify();
                        done
                    })
                    .unwrap_or(true);
                if done {
                    break;
                }
            }
        }));
        true
    }

    /// One frame of the glide; returns whether the target was reached.
    fn step_smooth_scroll(&mut self) -> bool {
        let (current, max) = self.list_scroll_offset();
        let target = px(f32::from(self.smooth.target).clamp(-f32::from(max), 0.));
        let diff = target - current;
        if diff.abs() <= px(0.5) {
            self.set_list_scroll_offset(target);
            return true;
        }
        // Reaches the target in about ten frames, slowing down at the end.
        self.set_list_scroll_offset(current + diff * 0.3);
        false
    }

    /// The list the wheel is over: search results, or the folder's list.
    fn list_scroll_handle(&self) -> &UniformListScrollHandle {
        if self.search.mode {
            &self.search.scroll
        } else {
            &self.scroll
        }
    }

    fn list_scroll_offset(&self) -> (Pixels, Pixels) {
        let state = self.list_scroll_handle().0.borrow();
        (
            state.base_handle.offset().y,
            state.base_handle.max_offset().y,
        )
    }

    fn set_list_scroll_offset(&self, y: Pixels) {
        let state = self.list_scroll_handle().0.borrow();
        let x = state.base_handle.offset().x;
        state.base_handle.set_offset(point(x, y));
    }
}
