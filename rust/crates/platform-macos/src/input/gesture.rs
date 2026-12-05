//! Internal, transport-independent execution of pointer gesture plans.

#[derive(Clone, Copy, Debug, PartialEq)]
pub(super) struct Placement {
    pub screen: (f64, f64),
    pub window_local: Option<(f64, f64)>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Kind {
    Move,
    PrimerDown,
    PrimerUp,
    Down,
    Dragged,
    Up,
}

#[derive(Clone, Copy, Debug)]
pub(super) struct Step {
    pub kind: Kind,
    pub placement: Placement,
    pub delay_ms: u64,
    pub phase: i64,
    pub click_state: i64,
}

#[derive(Clone, Copy)]
pub(super) enum RoutePolicy {
    Background,
    Window,
    Desktop,
}

#[derive(Clone, Copy)]
pub(super) enum Preparation {
    Warp,
    Associate,
    Wait40,
    Wait50,
}

pub(super) fn preparation(route: RoutePolicy, kind: Kind) -> &'static [Preparation] {
    use Preparation::*;
    match (route, kind) {
        (RoutePolicy::Window, Kind::Move) => &[Warp, Associate, Wait40],
        (RoutePolicy::Window, Kind::Dragged) => &[Warp],
        (RoutePolicy::Window, Kind::Up) => &[Wait50],
        _ => &[],
    }
}

pub(super) fn observes(route: RoutePolicy, kind: Kind) -> bool {
    !matches!(route, RoutePolicy::Desktop) || kind == Kind::Dragged
}

pub(super) trait GestureIo {
    type Event;
    fn prepare(&mut self, step: &Step);
    fn create(&mut self, step: &Step) -> anyhow::Result<Self::Event>;
    fn stamp(&mut self, event: &mut Self::Event, step: &Step);
    fn post(&mut self, event: &Self::Event, step: &Step);
    fn settle(&mut self, step: &Step);
    fn observe(&mut self, step: &Step);
    /// Record a button hold before posting a down event (HID routes only).
    fn note_button_down(&mut self, _step: &Step) {}
    /// Clear a button hold after posting its matching up event (HID routes only).
    fn note_button_up(&mut self, _step: &Step) {}
    /// Check for user-initiated foreground abort before continuing.
    fn check_abort(&mut self) -> anyhow::Result<()> {
        Ok(())
    }
    /// Label used in structured abort telemetry when this gesture's button is released.
    fn button_label(&self) -> &'static str {
        "Button(Left)"
    }
}

#[derive(Debug, PartialEq)]
pub(super) enum GestureOutcome {
    Completed,
    StoppedEarly { at: Placement },
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum ReleaseReceipt {
    HandedToTransport,
    NotArmed,
}

#[derive(Debug)]
pub(crate) struct GestureFailure {
    pub error: String,
    pub input_posted: bool,
    pub primer_receipt: ReleaseReceipt,
    pub button_receipt: ReleaseReceipt,
    pub abort: Option<super::escape_abort::StrokeAborted>,
}

impl std::fmt::Display for GestureFailure {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}", self.error)
    }
}
impl std::error::Error for GestureFailure {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        self.abort
            .as_ref()
            .map(|abort| abort as &(dyn std::error::Error + 'static))
    }
}

struct Reserved<E> {
    release: E,
    step: Step,
}

type SharedIo<'a, I> = std::rc::Rc<std::cell::RefCell<&'a mut I>>;

struct ButtonGuard<'a, I: GestureIo> {
    io: SharedIo<'a, I>,
    release: I::Event,
    step: Step,
    armed: bool,
}

impl<I: GestureIo> ButtonGuard<'_, I> {
    fn release_now(&mut self) -> ReleaseReceipt {
        if !self.armed {
            return ReleaseReceipt::NotArmed;
        }
        self.armed = false;
        let mut io = self.io.borrow_mut();
        io.stamp(&mut self.release, &self.step);
        io.post(&self.release, &self.step);
        io.note_button_up(&self.step);
        ReleaseReceipt::HandedToTransport
    }
}
impl<I: GestureIo> Drop for ButtonGuard<'_, I> {
    fn drop(&mut self) {
        self.release_now();
    }
}

pub(super) struct Prepared<E> {
    primer: Option<Reserved<E>>,
    button: Reserved<E>,
}

fn empty_failure(error: impl std::fmt::Display) -> GestureFailure {
    GestureFailure {
        error: error.to_string(),
        input_posted: false,
        primer_receipt: ReleaseReceipt::NotArmed,
        button_receipt: ReleaseReceipt::NotArmed,
        abort: None,
    }
}

pub(super) fn prepare_gesture<I: GestureIo>(
    io: &mut I,
    plan: &[Step],
) -> Result<Prepared<I::Event>, GestureFailure> {
    let build = |io: &mut I, step: Step| -> Result<Reserved<I::Event>, GestureFailure> {
        let release = io.create(&step).map_err(empty_failure)?;
        Ok(Reserved { release, step })
    };
    let primer = plan
        .iter()
        .find(|s| s.kind == Kind::PrimerUp)
        .copied()
        .map(|step| build(io, step))
        .transpose()?;
    let up = plan
        .iter()
        .find(|s| s.kind == Kind::Up)
        .copied()
        .ok_or_else(|| empty_failure("gesture has no release step"))?;
    let button = build(io, up)?;
    Ok(Prepared { primer, button })
}

pub(super) fn run_prepared<I: GestureIo>(
    io: &mut I,
    plan: Vec<Step>,
    prepared: Prepared<I::Event>,
    keep_going: impl FnMut() -> bool,
) -> Result<GestureOutcome, GestureFailure> {
    run_prepared_with_drag_hook(io, plan, prepared, keep_going, |_, _, _| Ok((false, None)))
}

// The hook may handle a drag step's wait and post further drag events. The
// release placement must be updated after each such post, so the existing
// button guard releases at the last delivered point on errors and panics.
pub(super) fn run_prepared_with_drag_hook<I: GestureIo>(
    io: &mut I,
    plan: Vec<Step>,
    prepared: Prepared<I::Event>,
    mut keep_going: impl FnMut() -> bool,
    mut hook: impl FnMut(&mut I, &Step, &mut Placement) -> anyhow::Result<(bool, Option<Placement>)>,
) -> Result<GestureOutcome, GestureFailure> {
    let io = std::rc::Rc::new(std::cell::RefCell::new(io));
    let mut primer = prepared.primer.map(|reserved| ButtonGuard {
        io: io.clone(),
        release: reserved.release,
        step: reserved.step,
        armed: false,
    });
    let mut button = ButtonGuard {
        io: io.clone(),
        release: prepared.button.release,
        step: prepared.button.step,
        armed: false,
    };
    let mut input_posted = false;
    let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(
        || -> anyhow::Result<GestureOutcome> {
            let mut stopped = None;
            for mut step in plan {
                if let Some(at) = stopped {
                    match step.kind {
                        Kind::Dragged => continue,
                        Kind::Up => step.placement = at,
                        _ => {}
                    }
                }
                if !matches!(step.kind, Kind::Up | Kind::PrimerUp) {
                    io.borrow_mut().check_abort()?;
                }
                io.borrow_mut().prepare(&step);
                if !matches!(step.kind, Kind::Up | Kind::PrimerUp) {
                    io.borrow_mut().check_abort()?;
                }
                let mut event = io.borrow_mut().create(&step)?;
                io.borrow_mut().stamp(&mut event, &step);
                if matches!(step.kind, Kind::Down | Kind::PrimerDown) {
                    io.borrow_mut().note_button_down(&step);
                }
                io.borrow_mut().post(&event, &step);
                input_posted = true;
                if matches!(step.kind, Kind::Up | Kind::PrimerUp) {
                    io.borrow_mut().note_button_up(&step);
                }
                match step.kind {
                    Kind::PrimerDown => {
                        if let Some(guard) = &mut primer {
                            guard.armed = true;
                            guard.step.placement = step.placement;
                        }
                    }
                    Kind::PrimerUp => {
                        if let Some(guard) = &mut primer {
                            guard.armed = false;
                        }
                    }
                    Kind::Down => {
                        button.armed = true;
                        button.step.placement = step.placement;
                    }
                    Kind::Dragged => button.step.placement = step.placement,
                    Kind::Up => button.armed = false,
                    Kind::Move => {}
                }
                if matches!(step.kind, Kind::Down | Kind::Dragged) {
                    io.borrow_mut().observe(&step);
                }
                let (handled_wait, destination) = if step.kind == Kind::Dragged && stopped.is_none()
                {
                    hook(*io.borrow_mut(), &step, &mut button.step.placement)?
                } else {
                    (false, None)
                };
                if !handled_wait {
                    io.borrow_mut().settle(&step);
                }
                if let Some(destination) = destination {
                    stopped = Some(destination);
                } else if step.kind == Kind::Dragged && stopped.is_none() && !keep_going() {
                    stopped = Some(step.placement);
                }
            }
            Ok(match stopped {
                Some(at) => GestureOutcome::StoppedEarly { at },
                None => GestureOutcome::Completed,
            })
        },
    ));
    match result {
        Ok(Ok(outcome)) => Ok(outcome),
        failure => {
            let (error, mut abort) = match failure {
                Ok(Err(error)) => {
                    let abort = error
                        .chain()
                        .find_map(|cause| cause.downcast_ref::<super::escape_abort::StrokeAborted>())
                        .cloned();
                    (error.to_string(), abort)
                }
                Err(payload) => (
                    payload
                        .downcast_ref::<&str>()
                        .map(|s| (*s).to_owned())
                        .or_else(|| payload.downcast_ref::<String>().cloned())
                        .unwrap_or_else(|| "gesture panicked".to_owned()),
                    None,
                ),
                Ok(Ok(_)) => unreachable!(),
            };
            let primer_receipt = primer
                .as_mut()
                .map_or(ReleaseReceipt::NotArmed, ButtonGuard::release_now);
            let button_receipt = button.release_now();
            if let Some(ref mut aborted) = abort {
                if primer_receipt == ReleaseReceipt::HandedToTransport {
                    aborted.released.push("Button(Left)".to_owned());
                }
                if button_receipt == ReleaseReceipt::HandedToTransport {
                    aborted.released.push(io.borrow().button_label().to_owned());
                }
            }
            Err(GestureFailure {
                error,
                input_posted,
                primer_receipt,
                button_receipt,
                abort,
            })
        }
    }
}

pub(super) fn run_gesture<I: GestureIo>(
    io: &mut I,
    plan: Vec<Step>,
    keep_going: impl FnMut() -> bool,
) -> Result<GestureOutcome, GestureFailure> {
    let prepared = prepare_gesture(io, &plan)?;
    run_prepared(io, plan, prepared, keep_going)
}

#[cfg(test)]
mod tests {
    use super::*;

    use super::RoutePolicy as Route;
    struct Fake {
        route: Route,
        ops: Vec<String>,
        fail: Option<Kind>,
        fail_at: Option<usize>,
        creates: usize,
        panic_at: Option<Placement>,
        posted: Vec<(Kind, Placement)>,
    }
    impl Fake {
        fn new(route: Route) -> Self {
            Self {
                route,
                ops: vec![],
                fail: None,
                fail_at: None,
                creates: 0,
                panic_at: None,
                posted: vec![],
            }
        }
    }
    impl GestureIo for Fake {
        type Event = Kind;
        fn prepare(&mut self, step: &Step) {
            for op in preparation(self.route, step.kind) {
                self.ops.push(
                    match op {
                        Preparation::Warp => "warp",
                        Preparation::Associate => "associate",
                        Preparation::Wait40 => "wait40",
                        Preparation::Wait50 => "wait50",
                    }
                    .into(),
                );
            }
        }
        fn create(&mut self, step: &Step) -> anyhow::Result<Kind> {
            self.ops.push(format!("create:{:?}", step.kind));
            self.creates += 1;
            if self.fail == Some(step.kind) || self.fail_at == Some(self.creates) {
                return Err(anyhow::anyhow!("injected create failure"));
            }
            Ok(step.kind)
        }
        fn stamp(&mut self, _: &mut Kind, step: &Step) {
            self.ops.push(format!("stamp:{:?}", step.kind));
        }
        fn post(&mut self, _: &Kind, step: &Step) {
            self.ops.push(format!("post:{:?}", step.kind));
            self.posted.push((step.kind, step.placement));
        }
        fn settle(&mut self, step: &Step) {
            if step.delay_ms > 0 {
                self.ops.push(format!("wait{}", step.delay_ms));
            }
        }
        fn observe(&mut self, step: &Step) {
            if observes(self.route, step.kind) {
                self.ops.push(format!("observe:{:?}", step.kind));
                assert_ne!(
                    self.panic_at,
                    Some(step.placement),
                    "injected observer panic"
                );
            }
        }
    }
    fn ops(route: Route, plan: Vec<Step>) -> Vec<String> {
        let mut fake = Fake::new(route);
        if matches!(route, Route::Desktop) {
            fake.ops
                .extend(["warp", "associate", "observe:start", "wait40"].map(str::to_owned));
        }
        let prepared = prepare_gesture(&mut fake, &plan).unwrap();
        if !matches!(route, Route::Background) {
            fake.ops.push("modifiers:down".into());
        }
        run_prepared(&mut fake, plan, prepared, || true).unwrap();
        if !matches!(route, Route::Background) {
            fake.ops
                .extend(["modifiers:up", "wait100"].map(str::to_owned));
        }
        fake.ops
    }
    #[test]
    fn a_create_failure_after_down_posts_exactly_one_release() {
        let mut fake = Fake::new(Route::Desktop);
        fake.fail = Some(Kind::Dragged);
        let plan = super::super::mouse::test_foreground_gesture_plan(true);
        assert!(run_gesture(&mut fake, plan, || true).is_err());
        assert_eq!(
            fake.ops
                .iter()
                .filter(|op| op.as_str() == "post:Up")
                .count(),
            1
        );
    }

    fn background_plan() -> Vec<Step> {
        super::super::mouse::background_gesture_plan((0.0, 0.0), (10.0, 10.0), 2, 20)
    }
    fn posted(fake: &Fake, kind: Kind) -> Vec<Placement> {
        fake.posted
            .iter()
            .filter_map(|(k, p)| (*k == kind).then_some(*p))
            .collect()
    }

    #[test]
    fn session_hook_failure_releases_once_at_last_posted_point() {
        let mut fake = Fake::new(Route::Background);
        let plan = background_plan();
        let prepared = prepare_gesture(&mut fake, &plan).unwrap();
        let destination = Placement {
            screen: (10.0, 10.0),
            window_local: None,
        };
        let failure = run_prepared_with_drag_hook(
            &mut fake,
            plan,
            prepared,
            || true,
            |io, step, release_at| {
                let mut moved = *step;
                moved.placement = destination;
                let mut event = io.create(&moved)?;
                io.stamp(&mut event, &moved);
                io.post(&event, &moved);
                *release_at = destination;
                anyhow::bail!("lost session observation")
            },
        )
        .unwrap_err();
        assert!(failure.input_posted);
        assert_eq!(failure.button_receipt, ReleaseReceipt::HandedToTransport);
        assert_eq!(posted(&fake, Kind::Up), vec![destination]);
        assert_eq!(posted(&fake, Kind::Down).len(), 1);
    }

    #[test]
    fn a_primer_up_failure_releases_the_left_button() {
        let mut fake = Fake::new(Route::Background);
        fake.fail_at = Some(5);
        let failure = run_gesture(&mut fake, background_plan(), || true).unwrap_err();
        assert_eq!(posted(&fake, Kind::PrimerDown).len(), 1);
        assert_eq!(posted(&fake, Kind::PrimerUp).len(), 1);
        assert!(posted(&fake, Kind::Down).is_empty());
        assert_eq!(failure.primer_receipt, ReleaseReceipt::HandedToTransport);
        assert_eq!(failure.button_receipt, ReleaseReceipt::NotArmed);
    }
    #[test]
    fn a_release_that_cannot_be_built_sends_no_down() {
        for fail_at in [1, 2] {
            let mut fake = Fake::new(Route::Background);
            fake.fail_at = Some(fail_at);
            let failure = run_gesture(&mut fake, background_plan(), || true).unwrap_err();
            assert!(fake.posted.is_empty());
            assert!(!failure.input_posted);
        }
    }
    #[test]
    fn primers_completed_then_a_later_failure_still_reports_input_posted() {
        let mut fake = Fake::new(Route::Background);
        fake.fail_at = Some(6);
        let failure = run_gesture(&mut fake, background_plan(), || true).unwrap_err();
        assert!(failure.input_posted);
        assert_eq!(failure.primer_receipt, ReleaseReceipt::NotArmed);
        assert_eq!(failure.button_receipt, ReleaseReceipt::NotArmed);
        assert_eq!(posted(&fake, Kind::PrimerUp).len(), 1);
    }
    #[test]
    fn observer_panic_at_down_and_each_dragged_releases_at_that_point() {
        let plan = background_plan();
        for expected in plan
            .iter()
            .filter(|s| matches!(s.kind, Kind::Down | Kind::Dragged))
            .map(|s| s.placement)
        {
            let mut fake = Fake::new(Route::Background);
            fake.panic_at = Some(expected);
            let failure = run_gesture(&mut fake, plan.clone(), || true).unwrap_err();
            assert_eq!(posted(&fake, Kind::Up), [expected]);
            assert_eq!(failure.button_receipt, ReleaseReceipt::HandedToTransport);
        }
    }
    #[test]
    fn keep_going_panic_releases() {
        let mut fake = Fake::new(Route::Background);
        let failure = run_gesture(&mut fake, background_plan(), || {
            panic!("injected keep going panic")
        })
        .unwrap_err();
        assert_eq!(posted(&fake, Kind::Up), posted(&fake, Kind::Dragged));
        assert_eq!(failure.button_receipt, ReleaseReceipt::HandedToTransport);
    }
    #[test]
    fn a_stopped_drag_whose_up_fails_to_build_releases_once() {
        let mut fake = Fake::new(Route::Background);
        fake.fail_at = Some(8);
        let failure = run_gesture(&mut fake, background_plan(), || false).unwrap_err();
        assert_eq!(posted(&fake, Kind::Up), posted(&fake, Kind::Dragged));
        assert_eq!(failure.button_receipt, ReleaseReceipt::HandedToTransport);
    }
    #[test]
    fn normal_and_stopped_completion_post_exactly_one_up() {
        for go in [true, false] {
            let mut fake = Fake::new(Route::Background);
            run_gesture(&mut fake, background_plan(), || go).unwrap();
            assert_eq!(posted(&fake, Kind::Up).len(), 1);
            assert_eq!(
                posted(&fake, Kind::Up).last(),
                posted(&fake, Kind::Dragged).last()
            );
        }
    }
    #[test]
    fn the_receipt_reports_handed_to_transport_not_confirmed() {
        let mut fake = Fake::new(Route::Background);
        fake.fail_at = Some(7);
        let failure = run_gesture(&mut fake, background_plan(), || true).unwrap_err();
        assert_eq!(failure.button_receipt, ReleaseReceipt::HandedToTransport);
    }

    #[test]
    fn foreground_err_and_panic_release_button_before_modifiers() {
        use core_graphics::event::CGEventFlags;
        use std::{cell::RefCell, rc::Rc};
        struct Keys(Rc<RefCell<Vec<String>>>);
        impl super::super::keyboard::ModifierIo for Keys {
            fn post_key(&mut self, _: u16, down: bool, flags: CGEventFlags) -> anyhow::Result<()> {
                self.0.borrow_mut().push(format!(
                    "key:{down}:{}",
                    flags.contains(CGEventFlags::CGEventFlagShift)
                ));
                Ok(())
            }
            fn pause(&mut self, _: std::time::Duration) {}
        }
        struct Pointer {
            log: Rc<RefCell<Vec<String>>>,
            flags: CGEventFlags,
            panic: bool,
        }
        impl GestureIo for Pointer {
            type Event = Kind;
            fn prepare(&mut self, _: &Step) {}
            fn create(&mut self, step: &Step) -> anyhow::Result<Kind> {
                if !self.panic && step.kind == Kind::Dragged {
                    return Err(anyhow::anyhow!("injected"));
                }
                Ok(step.kind)
            }
            fn stamp(&mut self, _: &mut Kind, _: &Step) {}
            fn post(&mut self, _: &Kind, step: &Step) {
                if matches!(step.kind, Kind::Down | Kind::Up) {
                    self.log.borrow_mut().push(format!(
                        "button:{:?}:{}",
                        step.kind,
                        self.flags.contains(CGEventFlags::CGEventFlagShift)
                    ));
                }
            }
            fn settle(&mut self, _: &Step) {}
            fn observe(&mut self, step: &Step) {
                if self.panic && step.kind == Kind::Down {
                    panic!("injected observer panic");
                }
            }
        }
        for panic in [false, true] {
            let log = Rc::new(RefCell::new(Vec::new()));
            let mut keys = Keys(log.clone());
            let result = super::super::keyboard::with_modifier_io(&mut keys, &["shift"], |flags| {
                let mut pointer = Pointer {
                    log: log.clone(),
                    flags,
                    panic,
                };
                run_gesture(
                    &mut pointer,
                    super::super::mouse::test_foreground_gesture_plan(false),
                    || true,
                )
                .map(|_| ())
                .map_err(Into::into)
            });
            assert!(result.is_err());
            assert_eq!(
                *log.borrow(),
                [
                    "key:true:true",
                    "button:Down:true",
                    "button:Up:true",
                    "key:false:false"
                ]
            );
        }
        let log = Rc::new(RefCell::new(Vec::new()));
        let mut keys = Keys(log.clone());
        let unwind = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            let _: anyhow::Result<()> =
                super::super::keyboard::with_modifier_io(&mut keys, &["shift"], |_| {
                    panic!("outer panic")
                });
        }));
        assert!(unwind.is_err());
        assert_eq!(*log.borrow(), ["key:true:true", "key:false:false"]);
    }

    #[test]
    fn every_creation_failure_after_down_releases_at_the_last_handoff() {
        for index in 7..=9 {
            let mut fake = Fake::new(Route::Background);
            fake.fail_at = Some(index);
            let failure = run_gesture(&mut fake, background_plan(), || true).unwrap_err();
            let expected = fake
                .posted
                .iter()
                .rev()
                .find(|(kind, _)| matches!(kind, Kind::Down | Kind::Dragged))
                .unwrap()
                .1;
            assert_eq!(posted(&fake, Kind::Up), [expected]);
            assert_eq!(failure.button_receipt, ReleaseReceipt::HandedToTransport);
        }
    }
    #[test]
    fn release_now_is_idempotent() {
        let mut fake = Fake::new(Route::Background);
        let step = *background_plan()
            .iter()
            .find(|step| step.kind == Kind::Up)
            .unwrap();
        {
            let io = std::rc::Rc::new(std::cell::RefCell::new(&mut fake));
            let mut guard = ButtonGuard {
                io,
                release: Kind::Up,
                step,
                armed: true,
            };
            assert_eq!(guard.release_now(), ReleaseReceipt::HandedToTransport);
            assert_eq!(guard.release_now(), ReleaseReceipt::NotArmed);
        }
        assert_eq!(posted(&fake, Kind::Up).len(), 1);
    }
    #[test]
    fn dropping_an_armed_guard_releases_once() {
        let mut fake = Fake::new(Route::Background);
        let step = *background_plan()
            .iter()
            .find(|step| step.kind == Kind::Up)
            .unwrap();
        {
            let io = std::rc::Rc::new(std::cell::RefCell::new(&mut fake));
            let _guard = ButtonGuard {
                io,
                release: Kind::Up,
                step,
                armed: true,
            };
        }
        assert_eq!(posted(&fake, Kind::Up).len(), 1);
    }

    #[test]
    fn background_release_is_stamped_like_the_planned_up() {
        use core_graphics::{event::CGEventFlags, geometry::CGPoint};
        use foreign_types::ForeignType;
        extern "C" {
            fn CGEventGetWindowLocation(event: *const std::ffi::c_void) -> CGPoint;
        }
        let (emergency, planned, last) = super::super::mouse::test_stamped_release_events(true);
        for (field, expected) in [(40, 4321), (51, 456), (91, 456), (92, 456), (58, 789)] {
            assert_eq!(emergency.get_integer_value_field(field), expected);
            assert_eq!(
                emergency.get_integer_value_field(field),
                planned.get_integer_value_field(field)
            );
        }
        assert_eq!(emergency.get_flags(), CGEventFlags::CGEventFlagShift);
        assert_eq!(emergency.get_flags(), planned.get_flags());
        assert_eq!(
            (emergency.location().x, emergency.location().y),
            last.screen
        );
        let local = unsafe { CGEventGetWindowLocation(emergency.as_ptr().cast()) };
        let planned_local = unsafe { CGEventGetWindowLocation(planned.as_ptr().cast()) };
        assert_eq!((local.x, local.y), (5.0, 5.0));
        assert_eq!((local.x, local.y), (planned_local.x, planned_local.y));
    }
    #[test]
    fn window_foreground_release_keeps_endpoint_local_interpolation() {
        use core_graphics::geometry::CGPoint;
        use foreign_types::ForeignType;
        extern "C" {
            fn CGEventGetWindowLocation(event: *const std::ffi::c_void) -> CGPoint;
        }
        let (emergency, planned, last) = super::super::mouse::test_stamped_release_events(false);
        assert_eq!(last.screen, (110.0, 220.0));
        assert_eq!(last.window_local, Some((6.0, 12.0)));
        let local = unsafe { CGEventGetWindowLocation(emergency.as_ptr().cast()) };
        let planned_local = unsafe { CGEventGetWindowLocation(planned.as_ptr().cast()) };
        assert_eq!((local.x, local.y), (6.0, 12.0));
        assert_eq!((local.x, local.y), (planned_local.x, planned_local.y));
        assert_eq!(
            (emergency.location().x, emergency.location().y),
            last.screen
        );
    }

    #[test]
    fn operation_order_matches_the_current_background() {
        let actual = ops(
            Route::Background,
            super::super::mouse::background_gesture_plan((0.0, 0.0), (10.0, 10.0), 1, 20),
        );
        assert_eq!(
            actual,
            [
                "create:PrimerUp",
                "create:Up",
                "create:Move",
                "stamp:Move",
                "post:Move",
                "wait15",
                "create:PrimerDown",
                "stamp:PrimerDown",
                "post:PrimerDown",
                "wait1",
                "create:PrimerUp",
                "stamp:PrimerUp",
                "post:PrimerUp",
                "wait100",
                "create:Down",
                "stamp:Down",
                "post:Down",
                "observe:Down",
                "wait30",
                "create:Dragged",
                "stamp:Dragged",
                "post:Dragged",
                "observe:Dragged",
                "wait50",
                "create:Up",
                "stamp:Up",
                "post:Up",
                "wait100"
            ],
            "mouse.rs:1102-1143,1254-1310 at 5e907ef1"
        );
    }
    #[test]
    fn operation_order_matches_the_current_window_foreground() {
        let actual = ops(
            Route::Window,
            super::super::mouse::test_foreground_gesture_plan(false),
        );
        assert_eq!(
            actual,
            [
                "create:Up",
                "modifiers:down",
                "warp",
                "associate",
                "wait40",
                "create:Move",
                "stamp:Move",
                "post:Move",
                "wait12",
                "create:Down",
                "stamp:Down",
                "post:Down",
                "observe:Down",
                "wait16",
                "warp",
                "create:Dragged",
                "stamp:Dragged",
                "post:Dragged",
                "observe:Dragged",
                "wait20",
                "wait50",
                "create:Up",
                "stamp:Up",
                "post:Up",
                "modifiers:up",
                "wait100"
            ],
            "mouse.rs:1409-1482 at 5e907ef1; keyboard.rs:717-761"
        );
    }
    #[test]
    fn operation_order_matches_the_current_desktop_foreground() {
        let actual = ops(
            Route::Desktop,
            super::super::mouse::test_foreground_gesture_plan(true),
        );
        assert_eq!(
            actual,
            [
                "warp",
                "associate",
                "observe:start",
                "wait40",
                "create:Up",
                "modifiers:down",
                "create:Move",
                "stamp:Move",
                "post:Move",
                "wait30",
                "create:Down",
                "stamp:Down",
                "post:Down",
                "wait16",
                "create:Dragged",
                "stamp:Dragged",
                "post:Dragged",
                "observe:Dragged",
                "wait20",
                "create:Up",
                "stamp:Up",
                "post:Up",
                "modifiers:up",
                "wait100"
            ],
            "mouse.rs:1534-1586 at 5e907ef1; keyboard.rs:717-761"
        );
    }

    #[test]
    fn foreground_drag_journals_button_before_down_and_clears_on_up_abort_and_drop() {
        use core_graphics::event::CGEventFlags;
        use std::{cell::RefCell, rc::Rc};

        struct JournaledPointer {
            log: Rc<RefCell<Vec<String>>>,
            abort_on_dragged: bool,
            posted: usize,
        }
        impl GestureIo for JournaledPointer {
            type Event = Kind;
            fn prepare(&mut self, _: &Step) {}
            fn create(&mut self, step: &Step) -> anyhow::Result<Kind> {
                Ok(step.kind)
            }
            fn stamp(&mut self, _: &mut Kind, _: &Step) {}
            fn post(&mut self, _: &Kind, step: &Step) {
                self.posted += 1;
                self.log.borrow_mut().push(format!("post:{:?}", step.kind));
            }
            fn settle(&mut self, _: &Step) {}
            fn observe(&mut self, _: &Step) {}
            fn note_button_down(&mut self, _: &Step) {
                self.log.borrow_mut().push("journal:down".into());
            }
            fn note_button_up(&mut self, _: &Step) {
                self.log.borrow_mut().push("journal:up".into());
            }
            fn check_abort(&mut self) -> anyhow::Result<()> {
                if self.abort_on_dragged && self.posted >= 2 {
                    return Err(anyhow::Error::new(
                        super::super::escape_abort::StrokeAborted {
                            inserted: self.posted,
                            released: Vec::new(),
                        },
                    ));
                }
                Ok(())
            }
        }

        // Normal completion: journal:down precedes post:Down, journal:up follows post:Up.
        let log = Rc::new(RefCell::new(Vec::new()));
        let mut normal = JournaledPointer {
            log: log.clone(),
            abort_on_dragged: false,
            posted: 0,
        };
        run_gesture(
            &mut normal,
            super::super::mouse::test_foreground_gesture_plan(true),
            || true,
        )
        .unwrap();
        assert_eq!(
            *log.borrow(),
            [
                "post:Move",
                "journal:down",
                "post:Down",
                "post:Dragged",
                "post:Up",
                "journal:up",
            ]
        );

        // Mid-drag abort inside with_modifier_io: releases button + journal:up + modifier up,
        // and surfaces a typed `aborted_by_user` refusal with both released inputs.
        struct Keys(Rc<RefCell<Vec<String>>>);
        impl super::super::keyboard::ModifierIo for Keys {
            fn post_key(&mut self, _: u16, down: bool, _: CGEventFlags) -> anyhow::Result<()> {
                self.0
                    .borrow_mut()
                    .push(if down { "mod:down" } else { "mod:up" }.into());
                Ok(())
            }
            fn pause(&mut self, _: std::time::Duration) {}
        }

        let log = Rc::new(RefCell::new(Vec::new()));
        let mut keys = Keys(log.clone());
        let err = super::super::keyboard::with_modifier_io(&mut keys, &["shift"], |_| {
            let mut pointer = JournaledPointer {
                log: log.clone(),
                abort_on_dragged: true,
                posted: 0,
            };
            run_gesture(
                &mut pointer,
                super::super::mouse::test_foreground_gesture_plan(true),
                || true,
            )
            .map(|_| ())
            .map_err(Into::into)
        })
        .unwrap_err();
        assert_eq!(
            *log.borrow(),
            [
                "mod:down",
                "post:Move",
                "journal:down",
                "post:Down",
                "post:Up",
                "journal:up",
                "mod:up",
            ]
        );
        let refusal = super::super::escape_abort::tool_result(&err)
            .expect("aborted drag must yield aborted_by_user refusal");
        let structured = refusal.structured_content.unwrap();
        assert_eq!(structured["code"], "aborted_by_user");
        assert_eq!(structured["effect"], "partial");
        assert_eq!(structured["effect_started"], true);
        assert_eq!(
            structured["released_inputs"],
            serde_json::json!(["Button(Left)", "shift"])
        );

        // Armed ButtonGuard drop posts Up and clears journal.
        let log = Rc::new(RefCell::new(Vec::new()));
        let mut drop_ptr = JournaledPointer {
            log: log.clone(),
            abort_on_dragged: false,
            posted: 0,
        };
        let step = *super::super::mouse::test_foreground_gesture_plan(true)
            .iter()
            .find(|s| s.kind == Kind::Up)
            .unwrap();
        {
            let io = std::rc::Rc::new(std::cell::RefCell::new(&mut drop_ptr));
            let _guard = ButtonGuard {
                io,
                release: Kind::Up,
                step,
                armed: true,
            };
        }
        assert_eq!(*log.borrow(), ["post:Up", "journal:up"]);
    }
}
