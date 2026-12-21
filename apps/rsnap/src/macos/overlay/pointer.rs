//! Preserve native button order and coalesce adjacent pointer positions.
use std::{cell::RefCell, collections::VecDeque};

use gpui::{Context, Pixels, Point, Window};

use crate::macos::{
	material::Frame,
	overlay::{Overlay, Phase, display_clock::Change},
};
use rsnap_capture_core::{CaptureMode, ToolbarItemKind};

#[derive(Default, PartialEq)]
pub(super) enum CopyClick {
	#[default]
	Idle,
	FirstDown,
	FirstUp,
	SecondDown,
}

impl CopyClick {
	pub(super) fn press(&mut self, count: usize, inside: bool) {
		*self = match count {
			1 if inside => Self::FirstDown,
			2 if inside && *self == Self::FirstUp => Self::SecondDown,
			_ => Self::Idle,
		};
	}

	pub(super) fn release(&mut self, inside: bool) -> bool {
		let pressed = std::mem::take(self);

		if inside && pressed == Self::FirstDown {
			*self = Self::FirstUp;
		}

		inside && pressed == Self::SecondDown
	}
}

fn inside_selection((left, top, width, height): Frame, x: f32, y: f32) -> bool {
	(left..left + width).contains(&x) && (top..top + height).contains(&y)
}

#[derive(Default)]
pub(super) struct PendingPointer(RefCell<VecDeque<(Point<Pixels>, Phase)>>);
impl PendingPointer {
	/// Return true when the new event is the only one left to dispatch.
	fn push(&self, point: Point<Pixels>, phase: Phase) -> bool {
		let mut events = self.0.borrow_mut();

		if phase.is_motion()
			&& let Some(last) = events.back_mut()
			&& last.1 == phase
		{
			last.0 = point;
		} else {
			events.push_back((point, phase));
		}

		events.len() == 1
	}

	fn pop(&self) -> Option<(Point<Pixels>, Phase)> {
		self.0.borrow_mut().pop_front()
	}
}

impl Phase {
	pub(super) fn is_motion(self) -> bool {
		matches!(self, Self::Move | Self::Drag)
	}
}

impl Overlay {
	pub(super) fn copy_target(&self, pos: Point<Pixels>, window: &Window) -> bool {
		let scene = self.core.scene_model();
		let Some(selection) = scene.frozen_selection else { return false };

		if scene.mode != CaptureMode::Frozen
			|| self.busy
			|| self.scroll.is_some()
			|| self.review.cutting
			|| self.size_drag.is_some()
			|| self.editor.as_ref().is_some_and(|e| e.editing_text())
			|| self.style_tool() == Some(ToolbarItemKind::Text)
		{
			return false;
		}

		let padding = f32::from(window.viewport_size().height) - self.frame.monitor.height as f32;

		inside_selection(self.selection_frame(selection), pos.x.into(), f32::from(pos.y) - padding)
	}

	pub(in crate::macos) fn native_pointer(
		&self,
		window: &Window,
		cx: &mut Context<Self>,
	) -> impl Fn(Point<Pixels>, Phase) + Clone + use<> {
		let pending = self.pending_pointer.clone();
		#[cfg(feature = "hud-bench")]
		let separate_backdrop = self.bench_backdrop.is_some();
		#[cfg(not(feature = "hud-bench"))]
		let separate_backdrop = false;
		let live_hover = self.shows_sampler() && self.material.is_some();
		let clock = self.display_clock.clone();
		let this = cx.weak_entity();
		let app = window.to_async(cx);
		let (wake, wakeups) = async_channel::bounded(1);

		cx.spawn_in(window, async move |this, cx| {
			while wakeups.recv().await.is_ok() {
				if this.update_in(cx, Self::present_native_pointer).is_err() {
					break;
				}
			}
		})
		.detach();

		move |point, phase| {
			let only_event = pending.push(point, phase);

			if phase.is_motion() {
				let immediate = separate_backdrop || live_hover && phase == Phase::Move;

				if !immediate && let Some(clock) = &clock {
					clock.request(Change::Pointer);

					return;
				}
				// Prepare native hover layers while AppKit still owns the input batch.
				// A nested event or queued button goes through the ordered drain.
				if immediate
					&& only_event
					&& this.update_in(&mut app.clone(), Self::present_native_pointer).is_ok()
				{
					return;
				}
			}

			let _ = wake.try_send(());
		}
	}

	fn present_native_pointer(&mut self, w: &mut Window, cx: &mut Context<Self>) {
		#[cfg(feature = "hud-bench")]
		let began = objc2_quartz_core::CACurrentMediaTime();

		if !self.drain_native_pointer(w, cx) || self.core.scene_model().mode != CaptureMode::Live {
			return;
		}
		if self.material.is_none() {
			self.request_live_frame(Change::Pointer, w, cx);

			return;
		}

		self.update_live(w);

		#[cfg(feature = "hud-bench")]
		let ready = objc2_quartz_core::CACurrentMediaTime();

		// AppKit commits the newest layer state when it finishes this batch of events.
		#[cfg(feature = "hud-bench")]
		super::display_clock::record_frame(
			began,
			None,
			ready,
			f32::from(self.pointer.x).floor() as i32,
			true,
		);
	}

	pub(super) fn drain_native_pointer(
		&mut self,
		window: &mut Window,
		cx: &mut Context<Self>,
	) -> bool {
		let mut moved = false;

		while let Some((point, phase)) = self.pending_pointer.pop() {
			// A release can freeze or close the capture in the middle of a batch.
			if self.core.scene_model().mode == CaptureMode::Live {
				moved |= self.apply_pointer(point, phase, window, cx);
			}
		}

		moved
	}
}

#[cfg(test)]
mod tests {
	use crate::macos::overlay::pointer::{CopyClick, PendingPointer, Phase, inside_selection};

	#[test]
	fn copy_requires_two_complete_clicks_inside_the_visible_image() {
		let frame = (20., 30., 80., 40.);
		let mut click = CopyClick::default();

		assert!(inside_selection(frame, 20., 30.));
		assert!(!inside_selection(frame, 100., 50.));
		assert!(!inside_selection(frame, 30., 70.));

		for (first_down, first_up, second_down, second_up) in [
			(false, true, true, true),
			(true, false, true, true),
			(true, true, false, true),
			(true, true, true, false),
			(true, true, true, true),
		] {
			click.press(1, first_down);
			assert!(!click.release(first_up));
			click.press(2, second_down);
			assert_eq!(
				click.release(second_up),
				first_down && first_up && second_down && second_up
			);
			assert!(!click.release(true));
		}
	}

	#[test]
	fn coalesce_motion_and_preserve_button_boundaries() {
		let pending = PendingPointer::default();
		let point = |x: f32| gpui::point(gpui::px(x), gpui::px(50.));

		for (i, phase) in [
			Phase::Move,
			Phase::Move,
			Phase::Down,
			Phase::Drag,
			Phase::Drag,
			Phase::Up,
			Phase::Move,
			Phase::Down,
			Phase::Up,
		]
		.into_iter()
		.enumerate()
		{
			let only_event = pending.push(point(i as f32), phase);

			assert_eq!(only_event, i < 2);
		}
		for (x, phase) in [
			(1., Phase::Move),
			(2., Phase::Down),
			(4., Phase::Drag),
			(5., Phase::Up),
			(6., Phase::Move),
			(7., Phase::Down),
			(8., Phase::Up),
		] {
			assert_eq!(pending.pop(), Some((point(x), phase)));
		}

		assert!(pending.pop().is_none());
	}
}
