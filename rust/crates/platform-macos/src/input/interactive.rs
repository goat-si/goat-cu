// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! Low-latency, stateful input delivery to one macOS window or display.
//!
//! A window session posts to the window's process (background) or through
//! the HID stream after activating it (persistent foreground). A display
//! session (`region`) has no window to address background input to, so it
//! only accepts persistent-foreground delivery and posts through the HID
//! stream at the region's global coordinates, exactly like physical input:
//! what a whole-desktop viewer needs to click the Dock, the menu bar or any
//! window.
//!
//! Automation tools intentionally trade latency for verification, focus
//! containment, and human-readable results. Interactive remoting has a
//! different contract: preserve the source device's event ordering and
//! semantics while doing as little work as possible between receipt and
//! native dispatch. This module provides that lower-level contract without
//! changing the existing one-shot tools.
//!
//! A session releases every key and button it still holds when it closes.
//! Foreground holds go through the HID stream and are journaled
//! ([`super::held_journal`]) so a killed process cannot leave them down.
//! [`InteractiveInputSession::abort`] stops a session ahead of its queue.

use std::{
    collections::BTreeSet,
    sync::{
        atomic::{AtomicBool, Ordering},
        mpsc::{self, Receiver, SyncSender, TrySendError},
        Arc, Condvar, Mutex,
    },
    thread::{self, JoinHandle},
    time::{Duration, Instant},
};

use core_graphics::{
    event::{
        CGEvent, CGEventFlags, CGEventTapLocation, CGEventType, CGMouseButton, EventField,
        ScrollEventUnit,
    },
    event_source::{CGEventSource, CGEventSourceStateID},
    geometry::CGPoint,
};
use foreign_types::ForeignType;

const TEXT_EVENT_UTF16_UNITS: usize = 20;
const SCROLL_PHASE_FIELD: u32 = 99;
const SCROLL_MOMENTUM_PHASE_FIELD: u32 = 123;
const ESCAPE_KEY_CODE: u16 = 53;
/// How long [`InteractiveInputSession::abort`] waits for the worker.
const ABORT_ACK_DEADLINE: Duration = Duration::from_millis(100);

// The event, batch, receipt and error types are the cross-platform contract
// in `cua_driver_core::interactive_input`; this module is the macOS native
// session behind it.
use cua_driver_core::interactive_input::extract_integral;
pub use cua_driver_core::interactive_input::{
    GesturePhase, InteractiveDeliveryMode, InteractiveInputBatch, InteractiveInputError,
    InteractiveInputEvent, InteractiveInputReceipt, KeyState, Modifier, PointerButton,
    PointerPhase,
};

#[derive(Debug, Clone)]
pub struct InteractiveInputConfig {
    /// Target window's process (0 for a display region).
    pub pid: i32,
    /// Target window (0 for a display region).
    pub window_id: u32,
    /// A display region in global logical points `(x, y, width, height)`,
    /// used instead of a window when set. Needs
    /// [`InteractiveDeliveryMode::PersistentForeground`].
    pub region: Option<(f64, f64, f64, f64)>,
    pub delivery_mode: InteractiveDeliveryMode,
    /// Number of batches waiting for the native worker. A full queue returns
    /// backpressure to the caller instead of silently dropping input.
    pub queue_capacity: usize,
}

impl InteractiveInputConfig {
    pub fn persistent_foreground(pid: i32, window_id: u32) -> Self {
        Self {
            pid,
            window_id,
            region: None,
            delivery_mode: InteractiveDeliveryMode::PersistentForeground,
            queue_capacity: 32,
        }
    }

    /// A display region (global logical points) with HID delivery.
    pub fn display(x: f64, y: f64, width: f64, height: f64) -> Self {
        Self {
            pid: 0,
            window_id: 0,
            region: Some((x, y, width, height)),
            delivery_mode: InteractiveDeliveryMode::PersistentForeground,
            queue_capacity: 32,
        }
    }
}

type Result<T> = std::result::Result<T, InteractiveInputError>;

struct WorkItem {
    batch: InteractiveInputBatch,
    reply: mpsc::Sender<Result<InteractiveInputReceipt>>,
}

enum Work {
    Batch(WorkItem),
    /// Wakes an idle worker to run the abort.
    Abort,
}

/// An abort request, shared by a session and its worker, and the worker's
/// acknowledgement that it ran and whether every release posted.
#[derive(Default)]
struct AbortSignal {
    requested: AtomicBool,
    done: Mutex<Option<bool>>,
    finished: Condvar,
}

impl AbortSignal {
    fn request(&self) {
        self.requested.store(true, Ordering::SeqCst);
    }

    fn is_requested(&self) -> bool {
        self.requested.load(Ordering::SeqCst)
    }

    fn acknowledge(&self, released: bool) {
        *self.done.lock().unwrap_or_else(|e| e.into_inner()) = Some(released);
        self.finished.notify_all();
    }

    /// The worker's result, or `None` when it did not answer in time.
    fn wait_acknowledged(&self, deadline: Duration) -> Option<bool> {
        let done = self.done.lock().unwrap_or_else(|e| e.into_inner());
        let (done, _) = self
            .finished
            .wait_timeout_while(done, deadline, |done| done.is_none())
            .unwrap_or_else(|e| e.into_inner());
        *done
    }
}

/// A persistent, thread-safe handle to one native input worker.
///
/// The worker owns and reuses one `CGEventSource`, pointer-button state, click
/// grouping, and fractional scroll residuals. Native CoreGraphics objects
/// never cross threads.
pub struct InteractiveInputSession {
    sender: Option<SyncSender<Work>>,
    worker: Mutex<Option<JoinHandle<()>>>,
    abort: Arc<AbortSignal>,
}

impl InteractiveInputSession {
    pub fn open(config: InteractiveInputConfig) -> Result<Self> {
        validate_config(&config)?;
        let capacity = config.queue_capacity.max(1);
        let (sender, receiver) = mpsc::sync_channel(capacity);
        let (ready_tx, ready_rx) = mpsc::channel();
        let abort = Arc::new(AbortSignal::default());
        let worker_abort = abort.clone();
        let worker = thread::Builder::new()
            .name(format!("cua-input-{}-{}", config.pid, config.window_id))
            .spawn(move || run_worker(config, receiver, ready_tx, worker_abort))
            .map_err(|e| InteractiveInputError::Native(e.to_string()))?;

        match ready_rx.recv() {
            Ok(Ok(())) => Ok(Self {
                sender: Some(sender),
                worker: Mutex::new(Some(worker)),
                abort,
            }),
            Ok(Err(error)) => {
                let _ = worker.join();
                Err(error)
            }
            Err(_) => {
                let _ = worker.join();
                Err(InteractiveInputError::Closed)
            }
        }
    }

    /// Deliver one ordered batch and wait only until CoreGraphics has accepted
    /// every event. This is a native-dispatch acknowledgement, not application
    /// state verification.
    pub fn dispatch(&self, batch: InteractiveInputBatch) -> Result<InteractiveInputReceipt> {
        validate_batch(&batch)?;
        if self.abort.is_requested() {
            return Err(InteractiveInputError::Closed);
        }
        let (reply, receipt) = mpsc::channel();
        let item = WorkItem { batch, reply };
        let sender = self.sender.as_ref().ok_or(InteractiveInputError::Closed)?;
        match sender.try_send(Work::Batch(item)) {
            Ok(()) => receipt.recv().map_err(|_| InteractiveInputError::Closed)?,
            Err(TrySendError::Full(_)) => Err(InteractiveInputError::Backpressure),
            Err(TrySendError::Disconnected(_)) => Err(InteractiveInputError::Closed),
        }
    }

    /// Stop the session ahead of its queue. The worker stops before its next
    /// event, drops the batches still queued, releases every key and button
    /// the session holds, then posts one Escape to cancel a drag or menu in
    /// progress. Later batches are refused as closed. Returns true only when
    /// the worker finished that within 100 ms and every release posted.
    pub fn abort(&self) -> bool {
        self.abort.request();
        if let Some(sender) = &self.sender {
            // With a full queue the worker is busy and sees the request
            // between events.
            let _ = sender.try_send(Work::Abort);
        }
        self.abort.wait_acknowledged(ABORT_ACK_DEADLINE) == Some(true)
    }
}

impl Drop for InteractiveInputSession {
    fn drop(&mut self) {
        // Disconnecting the final sender lets the worker drain accepted input
        // before exiting. No accepted key-up or pointer-up is discarded.
        self.sender.take();
        if let Ok(mut worker) = self.worker.lock() {
            if let Some(worker) = worker.take() {
                let _ = worker.join();
            }
        }
    }
}

fn validate_config(config: &InteractiveInputConfig) -> Result<()> {
    if let Some((x, y, width, height)) = config.region {
        if ![x, y, width, height].iter().all(|v| v.is_finite()) || width <= 0.0 || height <= 0.0 {
            return Err(InteractiveInputError::InvalidTarget(
                "display region must be finite with a positive size".to_owned(),
            ));
        }
        if config.delivery_mode == InteractiveDeliveryMode::Background {
            return Err(InteractiveInputError::WouldRequireActivation(
                "a display region has no window to address background input to".to_owned(),
            ));
        }
        return Ok(());
    }
    if config.pid <= 0 {
        return Err(InteractiveInputError::InvalidTarget(
            "pid must be positive".to_owned(),
        ));
    }
    if config.window_id == 0 {
        return Err(InteractiveInputError::InvalidTarget(
            "window_id must be non-zero".to_owned(),
        ));
    }
    target_window_bounds(config)?;
    Ok(())
}

fn target_window_bounds(config: &InteractiveInputConfig) -> Result<crate::windows::WindowBounds> {
    if let Some((x, y, width, height)) = config.region {
        return Ok(crate::windows::WindowBounds {
            x,
            y,
            width,
            height,
        });
    }
    crate::windows::all_windows()
        .into_iter()
        .find(|window| window.window_id == config.window_id && window.pid == config.pid)
        .map(|window| window.bounds)
        .ok_or_else(|| {
            InteractiveInputError::InvalidTarget(format!(
                "window {} is not owned by pid {}",
                config.window_id, config.pid
            ))
        })
}

fn validate_batch(batch: &InteractiveInputBatch) -> Result<()> {
    cua_driver_core::interactive_input::validate_batch(batch).map(|_| ())
}

fn run_worker(
    config: InteractiveInputConfig,
    receiver: Receiver<Work>,
    ready: mpsc::Sender<Result<()>>,
    abort: Arc<AbortSignal>,
) {
    let source = match CGEventSource::new(CGEventSourceStateID::HIDSystemState) {
        Ok(source) => source,
        Err(_) => {
            let _ = ready.send(Err(InteractiveInputError::Native(
                "CGEventSource::new failed".to_owned(),
            )));
            return;
        }
    };
    let bounds = match target_window_bounds(&config) {
        Ok(bounds) => bounds,
        Err(error) => {
            let _ = ready.send(Err(error));
            return;
        }
    };
    let mut state = NativeInputState::new(config, source, bounds);
    state.abort = abort;
    if let Err(error) = state.prepare_target() {
        let _ = ready.send(Err(error));
        return;
    }
    if ready.send(Ok(())).is_err() {
        return;
    }

    for work in receiver {
        let item = match work {
            Work::Abort => {
                state.finish_abort();
                continue;
            }
            Work::Batch(item) => item,
        };
        if state.abort.is_requested() {
            state.finish_abort();
            let _ = item.reply.send(Err(InteractiveInputError::Closed));
            continue;
        }
        let started = Instant::now();
        let result = state
            .dispatch_batch(&item.batch)
            .map(|()| InteractiveInputReceipt {
                through_sequence: item.batch.first_sequence + item.batch.events.len() as u64 - 1,
                event_count: item.batch.events.len(),
                dispatch_micros: started.elapsed().as_micros().min(u64::MAX as u128) as u64,
            });
        let _ = item.reply.send(result);
    }
    // The session closed: nothing it pressed stays down.
    state.release_held();
}

/// Dispatch `events` in order, stopping before the first event after an
/// abort request.
fn dispatch_until_abort<E>(
    events: &[E],
    aborted: impl Fn() -> bool,
    mut dispatch: impl FnMut(&E) -> Result<()>,
) -> Result<()> {
    for event in events {
        if aborted() {
            return Err(InteractiveInputError::Closed);
        }
        dispatch(event)?;
    }
    Ok(())
}

/// One step of releasing what a session holds.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Release {
    ButtonUp(PointerButton),
    KeyUp(u16),
    /// One Escape down and up, to cancel a drag or menu in progress.
    Escape,
}

/// The releases for held buttons and keys, in order: buttons first (they end
/// a drag), then the keys, then Escape when asked, so Escape is not combined
/// with a modifier still down.
fn release_steps(buttons: &[PointerButton], keys: &BTreeSet<u16>, escape: bool) -> Vec<Release> {
    buttons
        .iter()
        .copied()
        .map(Release::ButtonUp)
        .chain(keys.iter().copied().map(Release::KeyUp))
        .chain(escape.then_some(Release::Escape))
        .collect()
}

/// Track one button transition in `held`, the buttons pressed and not yet
/// released. Returns whether the set changed: a repeated down or an up for a
/// button that is not held changes nothing.
fn track_button(held: &mut Vec<PointerButton>, button: PointerButton, down: bool) -> bool {
    match (down, held.iter().position(|b| *b == button)) {
        (true, None) => {
            held.push(button);
            true
        }
        (false, Some(index)) => {
            held.remove(index);
            true
        }
        _ => false,
    }
}

fn held_button(button: PointerButton) -> super::held_journal::HeldInput {
    use super::held_journal::{HeldButton, HeldInput};
    HeldInput::Button {
        button: match button {
            PointerButton::Left => HeldButton::Left,
            PointerButton::Right => HeldButton::Right,
            PointerButton::Middle => HeldButton::Other,
        },
    }
}

struct NativeInputState {
    config: InteractiveInputConfig,
    source: CGEventSource,
    pressed_button: Option<PointerButton>,
    /// Every button this session pressed and has not released.
    held_buttons: Vec<PointerButton>,
    /// Keys this session pressed and has not released.
    held_keys: BTreeSet<u16>,
    /// Last normalized pointer position, where a release lands.
    last_pointer: (f64, f64),
    abort: Arc<AbortSignal>,
    abort_finished: bool,
    /// Whether every release of the abort posted.
    abort_released: bool,
    click_group_id: i64,
    scroll_residual_x: f64,
    scroll_residual_y: f64,
    bounds: crate::windows::WindowBounds,
    last_bounds_refresh: Instant,
}

impl NativeInputState {
    fn new(
        config: InteractiveInputConfig,
        source: CGEventSource,
        bounds: crate::windows::WindowBounds,
    ) -> Self {
        Self {
            config,
            source,
            pressed_button: None,
            held_buttons: Vec::new(),
            held_keys: BTreeSet::new(),
            last_pointer: (0.5, 0.5),
            abort: Arc::default(),
            abort_finished: false,
            abort_released: false,
            click_group_id: 1,
            scroll_residual_x: 0.0,
            scroll_residual_y: 0.0,
            bounds,
            last_bounds_refresh: Instant::now(),
        }
    }

    fn prepare_target(&self) -> Result<()> {
        // A display has no process to bring forward: input goes wherever
        // the pointer lands, like a physical mouse.
        if self.config.region.is_some() {
            return Ok(());
        }
        if self.config.delivery_mode == InteractiveDeliveryMode::PersistentForeground
            && crate::apps::frontmost_pid() != Some(self.config.pid)
        {
            if !crate::input::skylight::set_front_process_persistently(
                self.config.pid as libc::pid_t,
                self.config.window_id,
            ) {
                crate::apps::activate_pid(self.config.pid);
            }
            // Paid once when opening the session, never on the event hot path.
            thread::sleep(std::time::Duration::from_millis(40));
        }
        Ok(())
    }

    fn dispatch_batch(&mut self, batch: &InteractiveInputBatch) -> Result<()> {
        if self.config.region.is_none()
            && self.config.delivery_mode == InteractiveDeliveryMode::PersistentForeground
            && crate::apps::frontmost_pid() != Some(self.config.pid)
        {
            self.prepare_target()?;
        }
        self.refresh_bounds_if_due()?;
        let abort = self.abort.clone();
        let result = dispatch_until_abort(
            &batch.events,
            || abort.is_requested(),
            |event| self.dispatch_event(event),
        );
        if abort.is_requested() {
            self.finish_abort();
            return Err(InteractiveInputError::Closed);
        }
        result
    }

    /// Run the abort once: release everything held, post Escape, acknowledge.
    fn finish_abort(&mut self) {
        if !self.abort_finished {
            self.abort_finished = true;
            self.abort_released = self.release(true);
        }
        self.abort.acknowledge(self.abort_released);
    }

    /// Release every key and button this session still holds.
    fn release_held(&mut self) {
        if !self.release(false) {
            tracing::warn!("an interactive session could not release every held input");
        }
    }

    /// Post the releases; false when any failed to post.
    fn release(&mut self, escape: bool) -> bool {
        let steps = release_steps(&self.held_buttons, &self.held_keys, escape);
        let mut released = true;
        for step in steps {
            let result = match step {
                Release::ButtonUp(button) => {
                    let (x, y) = self.last_pointer;
                    self.pointer(PointerPhase::Up, Some(button), x, y, &[])
                }
                Release::KeyUp(code) => self.key_code(code, KeyState::Up, &[], false),
                Release::Escape => self.tap_escape(),
            };
            released &= result.is_ok();
        }
        released
    }

    fn tap_escape(&self) -> Result<()> {
        for down in [true, false] {
            let event = CGEvent::new_keyboard_event(self.source.clone(), ESCAPE_KEY_CODE, down)
                .map_err(|_| native("keyboard event creation failed"))?;
            event.set_flags(CGEventFlags::CGEventFlagNull);
            super::tag_synthetic_event(&event);
            self.post_keyboard(&event);
        }
        Ok(())
    }

    fn dispatch_event(&mut self, event: &InteractiveInputEvent) -> Result<()> {
        match event {
            InteractiveInputEvent::TextCommit { text } => self.commit_text(text),
            InteractiveInputEvent::Key {
                key,
                state,
                modifiers,
                repeat,
            } => self.key(key, *state, modifiers, *repeat),
            InteractiveInputEvent::Pointer {
                phase,
                button,
                x_normalized,
                y_normalized,
                modifiers,
            } => self.pointer(*phase, *button, *x_normalized, *y_normalized, modifiers),
            InteractiveInputEvent::Scroll {
                x_normalized,
                y_normalized,
                delta_x,
                delta_y,
                phase,
                momentum_phase,
                precise,
            } => self.scroll(
                *x_normalized,
                *y_normalized,
                *delta_x,
                *delta_y,
                *phase,
                *momentum_phase,
                *precise,
            ),
        }
    }

    fn commit_text(&self, text: &str) -> Result<()> {
        for chunk in text_event_chunks(text) {
            let down = CGEvent::new_keyboard_event(self.source.clone(), 0, true)
                .map_err(|_| native("keyboard down creation failed"))?;
            down.set_string_from_utf16_unchecked(&chunk);
            down.set_flags(CGEventFlags::CGEventFlagNull);
            super::tag_synthetic_event(&down);
            self.post_keyboard(&down);

            let up = CGEvent::new_keyboard_event(self.source.clone(), 0, false)
                .map_err(|_| native("keyboard up creation failed"))?;
            up.set_string_from_utf16_unchecked(&chunk);
            up.set_flags(CGEventFlags::CGEventFlagNull);
            super::tag_synthetic_event(&up);
            self.post_keyboard(&up);
        }
        Ok(())
    }

    fn key(
        &mut self,
        key: &str,
        state: KeyState,
        modifiers: &[Modifier],
        repeat: bool,
    ) -> Result<()> {
        let key_code = interactive_key_code(key)
            .map_err(|error| InteractiveInputError::InvalidBatch(error.to_string()))?;
        self.key_code(key_code, state, modifiers, repeat)
    }

    /// Post one key transition and track it. A key is held from its first
    /// down to its up; repeats do not add holds. Foreground holds are
    /// journaled around the post like [`super::key_hold`]'s.
    fn key_code(
        &mut self,
        key_code: u16,
        state: KeyState,
        modifiers: &[Modifier],
        repeat: bool,
    ) -> Result<()> {
        let event =
            CGEvent::new_keyboard_event(self.source.clone(), key_code, state == KeyState::Down)
                .map_err(|_| native("keyboard event creation failed"))?;
        event.set_flags(modifier_flags(modifiers));
        event.set_integer_value_field(EventField::KEYBOARD_EVENT_AUTOREPEAT, i64::from(repeat));
        super::tag_synthetic_event(&event);
        let journal = self.is_foreground();
        let input = super::held_journal::HeldInput::Key { code: key_code };
        if state == KeyState::Down {
            if self.held_keys.insert(key_code) && journal {
                super::held_journal::note_down(input);
            }
            self.post_keyboard(&event);
        } else {
            self.post_keyboard(&event);
            if self.held_keys.remove(&key_code) && journal {
                super::held_journal::note_up(input);
            }
        }
        Ok(())
    }

    fn pointer(
        &mut self,
        phase: PointerPhase,
        button: Option<PointerButton>,
        x_normalized: f64,
        y_normalized: f64,
        modifiers: &[Modifier],
    ) -> Result<()> {
        let (point, window_local) = self.resolve_point(x_normalized, y_normalized)?;
        self.last_pointer = (x_normalized, y_normalized);
        let effective_button = button
            .or(self.pressed_button)
            .unwrap_or(PointerButton::Left);
        let (event_type, cg_button) =
            if phase == PointerPhase::Move && button.is_none() && self.pressed_button.is_none() {
                (CGEventType::MouseMoved, CGMouseButton::Left)
            } else {
                pointer_event_type(phase, effective_button)
            };
        let event = CGEvent::new_mouse_event(self.source.clone(), event_type, point, cg_button)
            .map_err(|_| native("pointer event creation failed"))?;
        event.set_flags(modifier_flags(modifiers));
        super::tag_synthetic_event(&event);

        let releases = matches!(phase, PointerPhase::Up | PointerPhase::Cancel);
        let journal = self.is_foreground();
        if phase == PointerPhase::Down {
            self.pressed_button = Some(effective_button);
            self.click_group_id = self.click_group_id.wrapping_add(1).max(1);
            if track_button(&mut self.held_buttons, effective_button, true) && journal {
                super::held_journal::note_down(held_button(effective_button));
            }
        }
        self.post_pointer(
            &event,
            window_local,
            effective_button,
            matches!(phase, PointerPhase::Down | PointerPhase::Up),
        );
        if releases {
            if track_button(&mut self.held_buttons, effective_button, false) && journal {
                super::held_journal::note_up(held_button(effective_button));
            }
            // A button still held keeps dragging.
            self.pressed_button = self.held_buttons.last().copied();
        }
        Ok(())
    }

    #[allow(clippy::too_many_arguments)]
    fn scroll(
        &mut self,
        x_normalized: f64,
        y_normalized: f64,
        delta_x: f64,
        delta_y: f64,
        phase: GesturePhase,
        momentum_phase: GesturePhase,
        precise: bool,
    ) -> Result<()> {
        let (point, window_local) = self.resolve_point(x_normalized, y_normalized)?;
        self.scroll_residual_x += delta_x;
        self.scroll_residual_y += delta_y;
        let integral_x = extract_integral(&mut self.scroll_residual_x);
        let integral_y = extract_integral(&mut self.scroll_residual_y);

        // Preserve zero-delta phase transitions. AppKit uses the ended/cancelled
        // event to stop momentum and rubber-banding even when its delta is zero.
        if integral_x == 0
            && integral_y == 0
            && phase == GesturePhase::None
            && momentum_phase == GesturePhase::None
        {
            return Ok(());
        }

        let units = if precise {
            ScrollEventUnit::PIXEL
        } else {
            ScrollEventUnit::LINE
        };
        let event =
            CGEvent::new_scroll_event(self.source.clone(), units, 2, integral_y, integral_x, 0)
                .map_err(|_| native("scroll event creation failed"))?;
        event.set_integer_value_field(
            EventField::SCROLL_WHEEL_EVENT_IS_CONTINUOUS,
            i64::from(precise),
        );
        event.set_integer_value_field(SCROLL_PHASE_FIELD, scroll_phase_value(phase));
        event.set_integer_value_field(
            SCROLL_MOMENTUM_PHASE_FIELD,
            momentum_phase_value(momentum_phase),
        );
        super::tag_synthetic_event(&event);
        unsafe { CGEventSetLocation(event.as_ptr().cast(), point.x, point.y) };

        if self.is_foreground() {
            super::hid_history::post(|| event.post(CGEventTapLocation::HID));
        } else {
            super::mouse::post_mouse_event(
                self.config.pid,
                &event,
                Some(window_local),
                Some(self.config.window_id),
                Some(self.click_group_id),
                0,
                0,
                0,
            );
        }
        Ok(())
    }

    fn resolve_point(&self, x: f64, y: f64) -> Result<(CGPoint, (f64, f64))> {
        let local = (x * self.bounds.width, y * self.bounds.height);
        Ok((
            CGPoint::new(self.bounds.x + local.0, self.bounds.y + local.1),
            local,
        ))
    }

    fn refresh_bounds_if_due(&mut self) -> Result<()> {
        // Window enumeration is substantially more expensive than event
        // creation. A short cache preserves resize responsiveness without
        // putting a WindowServer round trip on every pointer sample.
        if self.config.region.is_none()
            && self.last_bounds_refresh.elapsed() >= Duration::from_millis(100)
        {
            self.bounds = target_window_bounds(&self.config)?;
            self.last_bounds_refresh = Instant::now();
        }
        Ok(())
    }

    fn post_keyboard(&self, event: &CGEvent) {
        if self.is_foreground() {
            super::hid_history::post(|| event.post(CGEventTapLocation::HID));
        } else {
            super::keyboard::post_keyboard_event(self.config.pid, event);
        }
    }

    fn post_pointer(
        &self,
        event: &CGEvent,
        window_local: (f64, f64),
        button: PointerButton,
        click: bool,
    ) {
        if self.is_foreground() {
            super::hid_history::post(|| event.post(CGEventTapLocation::HID));
        } else {
            super::mouse::post_mouse_event(
                self.config.pid,
                event,
                Some(window_local),
                Some(self.config.window_id),
                Some(self.click_group_id),
                i64::from(click),
                pointer_button_number(button),
                if click { 3 } else { 0 },
            );
        }
    }

    fn is_foreground(&self) -> bool {
        self.config.delivery_mode == InteractiveDeliveryMode::PersistentForeground
    }
}

fn modifier_flags(modifiers: &[Modifier]) -> CGEventFlags {
    modifiers
        .iter()
        .fold(CGEventFlags::CGEventFlagNull, |flags, modifier| {
            flags
                | match modifier {
                    Modifier::Command => CGEventFlags::CGEventFlagCommand,
                    Modifier::Shift => CGEventFlags::CGEventFlagShift,
                    Modifier::Option => CGEventFlags::CGEventFlagAlternate,
                    Modifier::Control => CGEventFlags::CGEventFlagControl,
                    Modifier::Function => CGEventFlags::CGEventFlagSecondaryFn,
                }
        })
}

fn pointer_event_type(phase: PointerPhase, button: PointerButton) -> (CGEventType, CGMouseButton) {
    match (phase, button) {
        (PointerPhase::Down, PointerButton::Left) => {
            (CGEventType::LeftMouseDown, CGMouseButton::Left)
        }
        (PointerPhase::Up | PointerPhase::Cancel, PointerButton::Left) => {
            (CGEventType::LeftMouseUp, CGMouseButton::Left)
        }
        (PointerPhase::Move, PointerButton::Left) => {
            (CGEventType::LeftMouseDragged, CGMouseButton::Left)
        }
        (PointerPhase::Down, PointerButton::Right) => {
            (CGEventType::RightMouseDown, CGMouseButton::Right)
        }
        (PointerPhase::Up | PointerPhase::Cancel, PointerButton::Right) => {
            (CGEventType::RightMouseUp, CGMouseButton::Right)
        }
        (PointerPhase::Move, PointerButton::Right) => {
            (CGEventType::RightMouseDragged, CGMouseButton::Right)
        }
        (PointerPhase::Down, PointerButton::Middle) => {
            (CGEventType::OtherMouseDown, CGMouseButton::Center)
        }
        (PointerPhase::Up | PointerPhase::Cancel, PointerButton::Middle) => {
            (CGEventType::OtherMouseUp, CGMouseButton::Center)
        }
        (PointerPhase::Move, PointerButton::Middle) => {
            (CGEventType::OtherMouseDragged, CGMouseButton::Center)
        }
    }
}

fn pointer_button_number(button: PointerButton) -> i64 {
    match button {
        PointerButton::Left => 0,
        PointerButton::Right => 1,
        PointerButton::Middle => 2,
    }
}

fn text_event_chunks(text: &str) -> Vec<Vec<u16>> {
    let mut chunks = Vec::new();
    let mut current = Vec::with_capacity(TEXT_EVENT_UTF16_UNITS);
    for character in text.chars() {
        let mut encoded = [0_u16; 2];
        let units = character.encode_utf16(&mut encoded);
        if !current.is_empty() && current.len() + units.len() > TEXT_EVENT_UTF16_UNITS {
            chunks.push(std::mem::take(&mut current));
            current = Vec::with_capacity(TEXT_EVENT_UTF16_UNITS);
        }
        current.extend_from_slice(units);
    }
    if !current.is_empty() {
        chunks.push(current);
    }
    chunks
}

fn scroll_phase_value(phase: GesturePhase) -> i64 {
    match phase {
        GesturePhase::None => 0,
        GesturePhase::MayBegin => 128,
        GesturePhase::Began => 1,
        GesturePhase::Changed => 2,
        GesturePhase::Ended => 4,
        GesturePhase::Cancelled => 8,
    }
}

fn momentum_phase_value(phase: GesturePhase) -> i64 {
    match phase {
        GesturePhase::None => 0,
        GesturePhase::Began | GesturePhase::MayBegin => 1,
        GesturePhase::Changed => 2,
        GesturePhase::Ended | GesturePhase::Cancelled => 3,
    }
}

fn native(message: &str) -> InteractiveInputError {
    InteractiveInputError::Native(message.to_owned())
}

extern "C" {
    fn CGEventSetLocation(event: *mut std::ffi::c_void, x: f64, y: f64);
}

/// Key code for a key name sent by a viewer.
///
/// The tool key table treats `delete` as Backspace, which is right for an
/// agent's `press_key`. A person's live keystrokes arrive with the DOM key
/// names, where `Delete` is forward delete and `Backspace` is its own key, so
/// `delete` resolves to the forward-delete key here.
fn interactive_key_code(key: &str) -> anyhow::Result<u16> {
    if key.trim().eq_ignore_ascii_case("delete") {
        return super::keyboard::key_name_to_code("forward_delete");
    }
    super::keyboard::key_name_to_code(key)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn display_regions_need_foreground_delivery() {
        let mut config = InteractiveInputConfig::display(0.0, 0.0, 1024.0, 768.0);
        assert!(validate_config(&config).is_ok());
        config.delivery_mode = InteractiveDeliveryMode::Background;
        assert!(matches!(
            validate_config(&config),
            Err(InteractiveInputError::WouldRequireActivation(_))
        ));
        let empty = InteractiveInputConfig::display(0.0, 0.0, 0.0, 768.0);
        assert!(matches!(
            validate_config(&empty),
            Err(InteractiveInputError::InvalidTarget(_))
        ));
    }

    #[test]
    fn display_regions_map_normalized_points_to_global_points() {
        // A secondary display left of the main one, at 1440x900 points.
        let config = InteractiveInputConfig::display(-1440.0, 0.0, 1440.0, 900.0);
        let bounds = target_window_bounds(&config).unwrap();
        let source = CGEventSource::new(CGEventSourceStateID::Private).unwrap();
        let state = NativeInputState::new(config, source, bounds);
        let (point, local) = state.resolve_point(0.5, 0.25).unwrap();
        assert_eq!((point.x, point.y), (-720.0, 225.0));
        assert_eq!(local, (720.0, 225.0));
        assert!(state.is_foreground());
        assert!(
            state.prepare_target().is_ok(),
            "a display activates nothing"
        );
    }

    #[test]
    fn a_viewers_delete_key_is_forward_delete_and_backspace_stays_backspace() {
        assert_eq!(interactive_key_code("delete").unwrap(), 117);
        assert_eq!(interactive_key_code("Delete").unwrap(), 117);
        assert_eq!(interactive_key_code("backspace").unwrap(), 51);
        assert_eq!(interactive_key_code("enter").unwrap(), 36);
    }

    #[test]
    fn maps_native_scroll_phases() {
        assert_eq!(scroll_phase_value(GesturePhase::MayBegin), 128);
        assert_eq!(scroll_phase_value(GesturePhase::Began), 1);
        assert_eq!(scroll_phase_value(GesturePhase::Changed), 2);
        assert_eq!(scroll_phase_value(GesturePhase::Ended), 4);
        assert_eq!(momentum_phase_value(GesturePhase::Changed), 2);
        assert_eq!(momentum_phase_value(GesturePhase::Ended), 3);
    }

    #[test]
    fn text_chunks_do_not_split_surrogate_pairs() {
        let chunks = text_event_chunks(&format!("{}😀", "a".repeat(19)));
        assert_eq!(chunks.len(), 2);
        assert_eq!(chunks[0].len(), 19);
        assert_eq!(chunks[1], "😀".encode_utf16().collect::<Vec<_>>());
    }

    #[test]
    fn an_abort_stops_a_batch_before_its_next_event() {
        let abort = AbortSignal::default();
        let mut dispatched = Vec::new();
        let result = dispatch_until_abort(
            &[1, 2, 3, 4],
            || abort.is_requested(),
            |event| {
                dispatched.push(*event);
                if *event == 2 {
                    abort.request();
                }
                Ok(())
            },
        );
        assert!(matches!(result, Err(InteractiveInputError::Closed)));
        assert_eq!(dispatched, [1, 2]);
    }

    #[test]
    fn an_abort_releases_the_button_then_keys_then_taps_escape() {
        let keys = BTreeSet::from([56, 0]);
        assert_eq!(
            release_steps(&[PointerButton::Left, PointerButton::Right], &keys, true),
            [
                Release::ButtonUp(PointerButton::Left),
                Release::ButtonUp(PointerButton::Right),
                Release::KeyUp(0),
                Release::KeyUp(56),
                Release::Escape,
            ]
        );
        // Closing a session releases without Escape.
        assert_eq!(
            release_steps(&[], &keys, false),
            [Release::KeyUp(0), Release::KeyUp(56)]
        );
        assert!(release_steps(&[], &BTreeSet::new(), false).is_empty());
    }

    /// A second button does not hide the first, and an up for a button that
    /// is not held releases nothing.
    #[test]
    fn every_held_button_is_tracked_until_its_own_up() {
        let mut held = Vec::new();
        assert!(track_button(&mut held, PointerButton::Left, true));
        assert!(track_button(&mut held, PointerButton::Right, true));
        assert!(
            !track_button(&mut held, PointerButton::Right, true),
            "repeat"
        );
        assert!(track_button(&mut held, PointerButton::Right, false));
        assert_eq!(held, [PointerButton::Left]);
        assert!(!track_button(&mut held, PointerButton::Middle, false));
        assert_eq!(held, [PointerButton::Left]);
    }

    #[test]
    fn an_abort_waits_for_the_worker_only_until_the_deadline() {
        let signal = AbortSignal::default();
        assert_eq!(signal.wait_acknowledged(Duration::ZERO), None);
        signal.acknowledge(false);
        assert_eq!(signal.wait_acknowledged(Duration::ZERO), Some(false));
        signal.acknowledge(true);
        assert_eq!(signal.wait_acknowledged(Duration::ZERO), Some(true));
    }

    #[test]
    fn an_aborted_session_refuses_later_batches() {
        let abort = Arc::new(AbortSignal::default());
        abort.request();
        let session = InteractiveInputSession {
            sender: None,
            worker: Mutex::new(None),
            abort,
        };
        let batch = InteractiveInputBatch {
            first_sequence: 1,
            events: vec![InteractiveInputEvent::TextCommit { text: "a".into() }],
        };
        assert!(matches!(
            session.dispatch(batch),
            Err(InteractiveInputError::Closed)
        ));
    }
}
