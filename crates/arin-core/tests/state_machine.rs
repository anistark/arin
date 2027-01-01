//! End-to-end state machine tests with no display and no socket.
//!
//! This file is the proof that the hard dependency rule pays for itself: the whole
//! daemon is exercised here through the platform traits, on any target, in milliseconds.

use arin_core::{
    Annotation, AnnotationKind, Approver, Capture, Config, Connection, Consent, Daemon, Decision,
    Error, Frame, MarkStyle, OrbState, Renderer, Rendering, Resolution, Resolver, Result, Rgb,
    ScrollWatcher,
};
use arin_protocol::*;
use futures::future::BoxFuture;
use std::sync::{Arc, Mutex};

const DISPLAY: DisplayId = DisplayId(1);

// fakes
#[derive(Default)]
struct FakeRenderer {
    drawn: Mutex<Vec<AnnotationId>>,
    cleared: Mutex<Vec<AnnotationId>>,
    states: Mutex<Vec<OrbState>>,
    /// The colour each annotation arrived with, in draw order.
    colors: Mutex<Vec<Rgb>>,
    /// Where each annotation was when it was last drawn, which is how a test sees a mark
    /// move without reaching inside the daemon's state.
    anchors: Mutex<std::collections::HashMap<AnnotationId, LogicalRect>>,
    /// What each annotation was, in draw order, for the tests that care what a message
    /// turned into rather than only that something was drawn.
    kinds: Mutex<Vec<AnnotationKind>>,
}

impl Renderer for FakeRenderer {
    fn displays(&self) -> Result<Vec<DisplayInfo>> {
        Ok(vec![DisplayInfo {
            id: DISPLAY,
            scale: 2.0,
            logical_size: [1728.0, 1117.0],
        }])
    }

    fn draw(&self, annotation: &Annotation) -> Result<()> {
        self.drawn.lock().unwrap().push(annotation.id.clone());
        self.colors.lock().unwrap().push(annotation.color);
        self.kinds.lock().unwrap().push(annotation.kind.clone());
        self.anchors
            .lock()
            .unwrap()
            .insert(annotation.id.clone(), annotation.anchor.screen_rect);
        Ok(())
    }

    fn clear(&self, id: &AnnotationId) -> Result<()> {
        self.cleared.lock().unwrap().push(id.clone());
        Ok(())
    }

    fn clear_all(&self) -> Result<()> {
        Ok(())
    }

    fn set_orb_state(&self, state: OrbState) -> Result<()> {
        self.states.lock().unwrap().push(state);
        Ok(())
    }
}

struct FakeCapture;

impl Capture for FakeCapture {
    fn capture(&self, display: DisplayId) -> Result<Frame> {
        Ok(Frame {
            display,
            scale: 2.0,
            logical_size: [1728.0, 1117.0],
            width: 3456,
            height: 2234,
            pixels: vec![0u8; 64].into(),
        })
    }
}

/// The same frames, plus a tally of how many were asked for.
///
/// The only way to assert that a refused request never read the screen. An approver saying
/// no and a capture never happening are two different claims, and the second is the one the
/// security finding is about.
#[derive(Default)]
struct CountingCapture {
    taken: Mutex<usize>,
}

impl CountingCapture {
    fn count(&self) -> usize {
        *self.taken.lock().unwrap()
    }
}

impl Capture for CountingCapture {
    fn capture(&self, display: DisplayId) -> Result<Frame> {
        *self.taken.lock().unwrap() += 1;
        FakeCapture.capture(display)
    }
}

struct FakeResolver {
    confidence: f64,
}

impl Resolver for FakeResolver {
    fn name(&self) -> &str {
        "fake"
    }

    fn is_remote(&self) -> bool {
        false
    }

    fn resolve<'a>(
        &'a self,
        _query: &'a str,
        _frame: &'a Frame,
    ) -> BoxFuture<'a, Result<Resolution>> {
        Box::pin(async move {
            Ok(Resolution {
                point: LogicalPoint::new(412.0, 88.0),
                rect: None,
                confidence: self.confidence,
            })
        })
    }
}

/// An approver that answers the same way every time, and counts how often it was asked.
///
/// The count is the interesting half. Whether a grant actually spares the user a second
/// prompt is not visible from the answer, only from how many times the question was put.
struct FakeApprover {
    answer: Decision,
    asked: Mutex<Vec<String>>,
}

impl FakeApprover {
    fn new(answer: Decision) -> Arc<Self> {
        Arc::new(Self {
            answer,
            asked: Mutex::new(Vec::new()),
        })
    }

    fn times_asked(&self) -> usize {
        self.asked.lock().unwrap().len()
    }
}

impl Approver for FakeApprover {
    fn ask<'a>(&'a self, request: &'a arin_core::consent::Request) -> BoxFuture<'a, Decision> {
        self.asked.lock().unwrap().push(request.query.clone());
        Box::pin(async move { self.answer })
    }
}

/// A daemon that will ground if the user says so, with a resolver behind it.
fn asking(approver: Arc<FakeApprover>) -> Arc<Daemon> {
    Arc::new(
        Daemon::new(
            Config {
                grounding: Consent::Ask,
                ..Config::with_socket_path("/tmp/arin-test.sock")
            },
            Arc::new(FakeRenderer::default()),
            Arc::new(FakeCapture),
        )
        .with_resolver(Arc::new(FakeResolver { confidence: 0.94 }))
        .with_approver(approver),
    )
}

/// A config that grounds without asking.
///
/// Spelled out in every test that grounds, rather than being the default, because the
/// default is to ask and a test has nobody to ask. Making the tests say so is what stops
/// the gate quietly regressing to open: a test that grounded because consent defaulted to
/// yes would pass for the wrong reason.
fn grounding_allowed() -> Config {
    Config {
        grounding: Consent::Always,
        ..Config::with_socket_path("/tmp/arin-test.sock")
    }
}

// harness
fn daemon() -> (Arc<Daemon>, Arc<FakeRenderer>) {
    let renderer = Arc::new(FakeRenderer::default());
    let daemon = Daemon::new(
        Config::with_socket_path("/tmp/arin-test.sock"),
        renderer.clone(),
        Arc::new(FakeCapture),
    );
    (Arc::new(daemon), renderer)
}

fn wrap(message: ClientMessage) -> Envelope<ClientMessage> {
    Envelope::current(message)
}

/// Open a connection that already holds a session.
async fn started(daemon: Arc<Daemon>) -> Connection {
    let mut conn = Connection::new(daemon);
    conn.handle(wrap(ClientMessage::SessionStart(SessionStart {
        client_name: "claude-code".into(),
    })))
    .await
    .expect("session_start");
    conn
}

// tests
#[tokio::test]
async fn session_start_returns_a_session_id() {
    let (daemon, _) = daemon();
    let mut conn = Connection::new(daemon.clone());

    let reply = conn
        .handle(wrap(ClientMessage::SessionStart(SessionStart {
            client_name: "claude-code".into(),
        })))
        .await
        .unwrap();

    let DaemonMessage::Ack(ack) = reply else {
        panic!("expected an ack, got {reply:?}");
    };
    assert!(ack.session_id.is_some());
    assert!(ack.annotation_id.is_none());
    assert_eq!(daemon.session_count(), 1);
}

#[tokio::test]
async fn a_point_is_drawn_and_acked_with_display_metadata() {
    let (daemon, renderer) = daemon();
    let mut conn = started(daemon.clone()).await;

    let reply = conn
        .handle(wrap(ClientMessage::Point(
            Point::at(412.0, 88.0, DISPLAY).with_label("Save"),
        )))
        .await
        .unwrap();

    let DaemonMessage::Ack(ack) = reply else {
        panic!("expected an ack, got {reply:?}");
    };
    assert!(ack.annotation_id.is_some());
    // Clients need the scale to convert screenshot pixels back to logical points.
    assert_eq!(ack.display.unwrap().scale, 2.0);
    // No resolver ran, so there is nothing to report about confidence.
    assert_eq!(ack.confidence, None);

    assert_eq!(renderer.drawn.lock().unwrap().len(), 1);
    assert_eq!(daemon.annotation_count(), 1);
}

#[tokio::test]
async fn messages_before_session_start_are_refused() {
    let (daemon, _) = daemon();
    let mut conn = Connection::new(daemon);

    let err = conn
        .handle(wrap(ClientMessage::Point(Point::at(1.0, 2.0, DISPLAY))))
        .await
        .unwrap_err();

    assert!(matches!(err, Error::NoSession));
}

#[tokio::test]
async fn an_unknown_display_is_rejected() {
    let (daemon, _) = daemon();
    let mut conn = started(daemon).await;

    let err = conn
        .handle(wrap(ClientMessage::Point(Point::at(
            1.0,
            2.0,
            DisplayId(99),
        ))))
        .await
        .unwrap_err();

    assert_eq!(err.code(), ErrorCode::UnknownDisplay);
}

#[tokio::test]
async fn the_query_form_needs_a_resolver() {
    let (daemon, _) = daemon();
    let mut conn = started(daemon).await;

    let err = conn
        .handle(wrap(ClientMessage::Point(Point::query(
            "the Submit button",
            DISPLAY,
        ))))
        .await
        .unwrap_err();

    assert_eq!(err.code(), ErrorCode::NoResolver);
}

#[tokio::test]
async fn a_confident_resolution_points_precisely() {
    let renderer = Arc::new(FakeRenderer::default());
    let daemon = Arc::new(
        Daemon::new(grounding_allowed(), renderer.clone(), Arc::new(FakeCapture))
            .with_resolver(Arc::new(FakeResolver { confidence: 0.94 })),
    );
    let mut conn = started(daemon).await;

    let reply = conn
        .handle(wrap(ClientMessage::Point(Point::query(
            "the Submit button",
            DISPLAY,
        ))))
        .await
        .unwrap();

    let DaemonMessage::Ack(ack) = reply else {
        panic!("expected an ack, got {reply:?}");
    };
    assert_eq!(ack.confidence, Some(0.94));
    assert_eq!(ack.resolved_coords, Some(LogicalPoint::new(412.0, 88.0)));
    assert_eq!(Rendering::for_confidence(0.94), Rendering::Point);

    // The orb should have thought about it before it pointed.
    let states = renderer.states.lock().unwrap();
    assert!(states.contains(&OrbState::Thinking));
    assert!(states.contains(&OrbState::Pointing));
}

#[tokio::test]
async fn an_unsure_resolution_falls_back_to_a_region() {
    let renderer = Arc::new(FakeRenderer::default());
    let daemon = Arc::new(
        Daemon::new(grounding_allowed(), renderer.clone(), Arc::new(FakeCapture))
            .with_resolver(Arc::new(FakeResolver { confidence: 0.42 })),
    );
    let mut conn = started(daemon).await;

    conn.handle(wrap(ClientMessage::Point(Point::query(
        "something",
        DISPLAY,
    ))))
    .await
    .unwrap();

    assert_eq!(Rendering::for_confidence(0.42), Rendering::Region);
}

#[tokio::test]
async fn a_session_cannot_clear_another_sessions_annotation() {
    let (daemon, _) = daemon();

    let mut owner = started(daemon.clone()).await;
    let reply = owner
        .handle(wrap(ClientMessage::Point(Point::at(10.0, 10.0, DISPLAY))))
        .await
        .unwrap();
    let DaemonMessage::Ack(ack) = reply else {
        panic!("expected an ack");
    };
    let victim = ack.annotation_id.unwrap();

    let mut intruder = started(daemon.clone()).await;
    let err = intruder
        .handle(wrap(ClientMessage::Clear(Clear::one(victim.clone()))))
        .await
        .unwrap_err();

    assert_eq!(err.code(), ErrorCode::NotOwner);
    assert_eq!(daemon.annotation_count(), 1, "the annotation must survive");
}

#[tokio::test]
async fn a_missing_annotation_is_indistinguishable_from_someone_elses() {
    let (daemon, _) = daemon();
    let mut conn = started(daemon).await;

    let err = conn
        .handle(wrap(ClientMessage::Clear(Clear::one(AnnotationId::new(
            "a_does_not_exist",
        )))))
        .await
        .unwrap_err();

    assert_eq!(err.code(), ErrorCode::NotOwner);
}

#[tokio::test]
async fn clear_all_only_touches_your_own() {
    let (daemon, _) = daemon();

    let mut a = started(daemon.clone()).await;
    a.handle(wrap(ClientMessage::Point(Point::at(1.0, 1.0, DISPLAY))))
        .await
        .unwrap();

    let mut b = started(daemon.clone()).await;
    b.handle(wrap(ClientMessage::Point(Point::at(2.0, 2.0, DISPLAY))))
        .await
        .unwrap();
    assert_eq!(daemon.annotation_count(), 2);

    b.handle(wrap(ClientMessage::Clear(Clear::all())))
        .await
        .unwrap();

    assert_eq!(daemon.annotation_count(), 1, "only b's annotation goes");
}

#[tokio::test]
async fn session_end_clears_that_sessions_annotations() {
    let (daemon, renderer) = daemon();
    let mut conn = started(daemon.clone()).await;

    conn.handle(wrap(ClientMessage::Point(Point::at(1.0, 1.0, DISPLAY))))
        .await
        .unwrap();
    conn.handle(wrap(ClientMessage::Highlight(Highlight::over(
        LogicalRect::new(0.0, 0.0, 100.0, 50.0),
        DISPLAY,
    ))))
    .await
    .unwrap();
    assert_eq!(daemon.annotation_count(), 2);

    // Acked, not answered with an `invalidated`. Every request gets an ack or an error,
    // which is what leaves `invalidated` free to mean "unsolicited" and nothing else.
    let reply = conn.handle(wrap(ClientMessage::SessionEnd)).await.unwrap();
    assert!(matches!(reply, DaemonMessage::Ack(_)), "got {reply:?}");
    assert_eq!(daemon.annotation_count(), 0);
    assert_eq!(daemon.session_count(), 0);
    assert_eq!(renderer.cleared.lock().unwrap().len(), 2);
}

#[tokio::test]
async fn dropping_a_connection_ends_the_session() {
    let (daemon, _) = daemon();
    {
        let mut conn = started(daemon.clone()).await;
        conn.handle(wrap(ClientMessage::Point(Point::at(1.0, 1.0, DISPLAY))))
            .await
            .unwrap();
        assert_eq!(daemon.annotation_count(), 1);
    }
    // A client that crashes mid-explanation must not leave marks on the screen.
    assert_eq!(daemon.annotation_count(), 0);
    assert_eq!(daemon.session_count(), 0);
}

/// The fallback path, exercised directly. A scroll only reaches this when no single
/// movement accounts for what changed, which the tests at the bottom of this file cover.
#[tokio::test]
async fn invalidating_a_display_takes_everything_on_it() {
    let (daemon, _) = daemon();
    let mut conn = started(daemon.clone()).await;

    conn.handle(wrap(ClientMessage::Point(Point::at(1.0, 1.0, DISPLAY))))
        .await
        .unwrap();
    conn.handle(wrap(ClientMessage::Point(Point::at(2.0, 2.0, DISPLAY))))
        .await
        .unwrap();

    let invalidated = daemon.invalidate_display(DISPLAY, InvalidationReason::Scroll);

    assert_eq!(invalidated.len(), 2);
    assert!(
        invalidated
            .iter()
            .all(|i| i.reason == InvalidationReason::Scroll)
    );
    assert_eq!(daemon.annotation_count(), 0);
}

#[tokio::test]
async fn an_incompatible_major_version_is_refused() {
    let (daemon, _) = daemon();
    let mut conn = Connection::new(daemon);

    let err = conn
        .handle(Envelope::new(Version::new(1, 0), ClientMessage::SessionEnd))
        .await
        .unwrap_err();

    assert_eq!(err.code(), ErrorCode::VersionUnsupported);
}

#[tokio::test]
async fn a_future_minor_version_is_accepted() {
    let (daemon, _) = daemon();
    let mut conn = Connection::new(daemon);

    let reply = conn
        .handle(Envelope::new(
            Version::new(0, 9),
            ClientMessage::SessionStart(SessionStart {
                client_name: "from-the-future".into(),
            }),
        ))
        .await;

    assert!(reply.is_ok());
}

#[tokio::test]
async fn a_textbox_is_pinned_to_its_anchor() {
    let (daemon, _) = daemon();
    let mut conn = started(daemon.clone()).await;

    let reply = conn
        .handle(wrap(ClientMessage::Textbox(Textbox::new(
            Anchor::new(LogicalRect::new(100.0, 200.0, 340.0, 90.0), DISPLAY),
            "This paragraph is the counterargument.",
        ))))
        .await
        .unwrap();

    assert!(matches!(reply, DaemonMessage::Ack(_)));
    assert_eq!(daemon.annotation_count(), 1);
}

#[tokio::test]
async fn a_straight_path_still_produces_a_drawable_anchor() {
    let (daemon, _) = daemon();
    let mut conn = started(daemon.clone()).await;

    // Every point on one horizontal line: the naive bounding box has zero height.
    conn.handle(wrap(ClientMessage::Draw(Draw::new(
        DISPLAY,
        vec![[100.0, 200.0], [140.0, 200.0], [180.0, 200.0]],
    ))))
    .await
    .unwrap();

    assert_eq!(daemon.annotation_count(), 1);
}

// arrows

#[tokio::test]
async fn an_arrow_is_drawn_and_anchored_over_both_ends() {
    let (daemon, renderer) = daemon();
    let mut conn = started(daemon.clone()).await;

    let reply = conn
        .handle(wrap(ClientMessage::Arrow(Arrow::new(
            DISPLAY,
            ArrowEnd::coords(120.0, 600.0),
            ArrowEnd::coords(412.0, 88.0),
        ))))
        .await
        .unwrap();

    let DaemonMessage::Ack(ack) = reply else {
        panic!("expected an ack, got {reply:?}");
    };
    let id = ack.annotation_id.expect("an arrow is a mark");
    assert_eq!(daemon.annotation_count(), 1);

    // The anchor is the bounding box of the whole curve, so both ends sit inside it
    // and the scroll watcher follows the arrow the way it follows any path.
    let anchors = renderer.anchors.lock().unwrap();
    let bounds = anchors.get(&id).expect("drawn");
    for (x, y) in [(120.0, 600.0), (412.0, 88.0)] {
        assert!(
            bounds.x <= x
                && x <= bounds.x + bounds.width
                && bounds.y <= y
                && y <= bounds.y + bounds.height,
            "({x}, {y}) fell outside the anchor {bounds:?}"
        );
    }
}

#[tokio::test]
async fn an_arrow_resolves_named_ends_against_the_display() {
    let (daemon, renderer) = daemon();
    let mut conn = started(daemon.clone()).await;

    let reply = conn
        .handle(wrap(ClientMessage::Arrow(Arrow::new(
            DISPLAY,
            ArrowEnd::named("top-left"),
            ArrowEnd::named("70%,30%"),
        ))))
        .await
        .unwrap();

    let DaemonMessage::Ack(ack) = reply else {
        panic!("expected an ack, got {reply:?}");
    };
    let anchors = renderer.anchors.lock().unwrap();
    let bounds = anchors.get(&ack.annotation_id.unwrap()).unwrap();
    // The display is 1728x1117, so the head lands at 70% of one and 30% of the other.
    let (to_x, to_y) = (1728.0 * 0.7, 1117.0 * 0.3);
    assert!(
        bounds.x + bounds.width >= to_x && bounds.y <= to_y,
        "the resolved head ({to_x}, {to_y}) fell outside the anchor {bounds:?}"
    );
}

/// `"50%,50%"` and `"center"` are two spellings of one place, which only the daemon can
/// notice, since only it knows the display they resolve against.
#[tokio::test]
async fn an_arrow_whose_ends_meet_after_resolution_is_refused() {
    let (daemon, renderer) = daemon();
    let mut conn = started(daemon.clone()).await;

    let err = conn
        .handle(wrap(ClientMessage::Arrow(Arrow::new(
            DISPLAY,
            ArrowEnd::named("50%,50%"),
            ArrowEnd::named("center"),
        ))))
        .await
        .unwrap_err();

    assert_eq!(err.code(), ErrorCode::BadSchema);
    assert_eq!(daemon.annotation_count(), 0);
    assert!(renderer.drawn.lock().unwrap().is_empty());
}

// time to live

/// A daemon whose config differs from the harness default.
fn daemon_with(config: Config) -> (Arc<Daemon>, Arc<FakeRenderer>) {
    let renderer = Arc::new(FakeRenderer::default());
    let daemon = Daemon::new(config, renderer.clone(), Arc::new(FakeCapture));
    (Arc::new(daemon), renderer)
}

fn expiring_config(default_ttl: Option<std::time::Duration>) -> Config {
    Config {
        default_ttl,
        ..Config::with_socket_path("/tmp/arin-test.sock")
    }
}

fn ack(reply: DaemonMessage) -> Ack {
    match reply {
        DaemonMessage::Ack(ack) => ack,
        other => panic!("expected an ack, got {other:?}"),
    }
}

/// Long enough for a one millisecond ttl to be comfortably past.
async fn let_it_expire() {
    tokio::time::sleep(std::time::Duration::from_millis(10)).await;
}

#[tokio::test]
async fn a_ttl_expires_the_annotation() {
    let (daemon, renderer) = daemon();
    let mut conn = started(daemon.clone()).await;

    conn.handle(wrap(ClientMessage::Point(
        Point::at(1.0, 1.0, DISPLAY).with_ttl_ms(Some(1)),
    )))
    .await
    .unwrap();
    assert_eq!(daemon.annotation_count(), 1);

    let_it_expire().await;
    let expired = daemon.expire_annotations();

    assert_eq!(expired.len(), 1);
    assert_eq!(expired[0].reason, InvalidationReason::Ttl);
    assert_eq!(daemon.annotation_count(), 0);
    assert_eq!(renderer.cleared.lock().unwrap().len(), 1);
}

#[tokio::test]
async fn an_annotation_with_no_ttl_is_never_swept() {
    let (daemon, _) = daemon();
    let mut conn = started(daemon.clone()).await;

    conn.handle(wrap(ClientMessage::Point(Point::at(1.0, 1.0, DISPLAY))))
        .await
        .unwrap();

    let_it_expire().await;
    assert!(daemon.expire_annotations().is_empty());
    assert_eq!(daemon.annotation_count(), 1);
}

#[tokio::test]
async fn a_clients_ttl_wins_over_the_daemon_default() {
    // A default long enough that the sweep below can only be the client's own ttl.
    let (daemon, _) = daemon_with(expiring_config(Some(std::time::Duration::from_secs(3600))));
    let mut conn = started(daemon.clone()).await;

    conn.handle(wrap(ClientMessage::Point(
        Point::at(1.0, 1.0, DISPLAY).with_ttl_ms(Some(1)),
    )))
    .await
    .unwrap();

    let_it_expire().await;
    assert_eq!(daemon.expire_annotations().len(), 1);
}

#[tokio::test]
async fn the_default_ttl_applies_when_a_client_asks_for_nothing() {
    let (daemon, _) = daemon_with(expiring_config(Some(std::time::Duration::from_millis(1))));
    let mut conn = started(daemon.clone()).await;

    // Every drawing message, since each one has to reach for the default separately.
    let messages = [
        ClientMessage::Point(Point::at(1.0, 1.0, DISPLAY)),
        ClientMessage::Highlight(Highlight::over(
            LogicalRect::new(0.0, 0.0, 10.0, 10.0),
            DISPLAY,
        )),
        ClientMessage::Textbox(Textbox::new(
            Anchor::new(LogicalRect::new(0.0, 0.0, 10.0, 10.0), DISPLAY),
            "text",
        )),
        ClientMessage::Draw(Draw::new(DISPLAY, vec![[0.0, 0.0], [10.0, 10.0]])),
    ];
    let mut settles_in = 0;
    for message in messages {
        let reply = ack(conn.handle(wrap(message)).await.unwrap());
        settles_in = settles_in.max(reply.starts_in_ms.unwrap_or(0) + reply.reveal_ms.unwrap_or(0));
    }

    // The time to live counts from when the ink is finished, and two of these are drawn on.
    tokio::time::sleep(std::time::Duration::from_millis(settles_in)).await;
    let_it_expire().await;
    assert_eq!(daemon.expire_annotations().len(), 4);
    assert_eq!(daemon.annotation_count(), 0);
}

/// The bug this guards: an expiry changes the screen, and scroll detection compares
/// captures. Without a bumped generation the vanishing mark reads as the page moving and
/// takes every other annotation on that display with it.
#[tokio::test]
async fn expiring_counts_as_the_daemon_changing_the_screen() {
    let (daemon, _) = daemon();
    let mut conn = started(daemon.clone()).await;

    conn.handle(wrap(ClientMessage::Point(
        Point::at(1.0, 1.0, DISPLAY).with_ttl_ms(Some(1)),
    )))
    .await
    .unwrap();

    let before = daemon.render_generation();
    let_it_expire().await;
    daemon.expire_annotations();

    assert!(
        daemon.render_generation() > before,
        "an expiry has to bump the render generation"
    );
}

/// A sweep that expires nothing must not claim the screen changed, or scroll detection
/// re-baselines on every tick and stops noticing real scrolling.
#[tokio::test]
async fn a_sweep_that_expires_nothing_changes_nothing() {
    let (daemon, _) = daemon();
    let mut conn = started(daemon.clone()).await;

    conn.handle(wrap(ClientMessage::Point(Point::at(1.0, 1.0, DISPLAY))))
        .await
        .unwrap();

    let before = daemon.render_generation();
    assert!(daemon.expire_annotations().is_empty());
    assert_eq!(daemon.render_generation(), before);
}

#[tokio::test]
async fn a_zero_ttl_is_refused_rather_than_drawn_and_removed() {
    let (daemon, _) = daemon();
    let mut conn = started(daemon.clone()).await;

    let error = conn
        .handle(wrap(ClientMessage::Point(
            Point::at(1.0, 1.0, DISPLAY).with_ttl_ms(Some(0)),
        )))
        .await
        .expect_err("a zero ttl should be refused");

    assert_eq!(error.to_wire().code, ErrorCode::BadSchema);
    assert_eq!(daemon.annotation_count(), 0);
}

// annotation colour

/// A capture that returns a real frame of one flat colour, so the contrast picker has
/// something to look at. The harness `FakeCapture` deliberately returns a truncated
/// buffer, which is its own test.
struct FlatCapture(Rgb);

impl Capture for FlatCapture {
    fn capture(&self, display: DisplayId) -> Result<Frame> {
        let (w, h) = (64usize, 64usize);
        let mut pixels = vec![0u8; w * h * 4];
        for px in pixels.as_chunks_mut::<4>().0 {
            px[0] = self.0.b;
            px[1] = self.0.g;
            px[2] = self.0.r;
            px[3] = 255;
        }
        Ok(Frame {
            display,
            scale: 1.0,
            logical_size: [1728.0, 1117.0],
            width: w as u32,
            height: h as u32,
            pixels: pixels.into(),
        })
    }
}

fn daemon_over(background: Rgb, config: Config) -> (Arc<Daemon>, Arc<FakeRenderer>) {
    let renderer = Arc::new(FakeRenderer::default());
    let daemon = Daemon::new(config, renderer.clone(), Arc::new(FlatCapture(background)));
    (Arc::new(daemon), renderer)
}

fn config() -> Config {
    Config::with_socket_path("/tmp/arin-test.sock")
}

#[tokio::test]
async fn a_mark_on_a_dark_screen_keeps_the_default_colour() {
    let (daemon, renderer) = daemon_over(Rgb::new(0x1E, 0x1E, 0x1E), config());
    let mut conn = started(daemon).await;

    conn.handle(wrap(ClientMessage::Point(Point::at(1.0, 1.0, DISPLAY))))
        .await
        .unwrap();

    assert_eq!(
        renderer.colors.lock().unwrap()[0],
        arin_core::contrast::DEFAULT
    );
}

#[tokio::test]
async fn a_mark_over_its_own_colour_moves_away_from_it() {
    // The case a fixed colour cannot survive: the screen is already the mark's colour.
    let (daemon, renderer) = daemon_over(arin_core::contrast::DEFAULT, config());
    let mut conn = started(daemon).await;

    conn.handle(wrap(ClientMessage::Highlight(Highlight::over(
        LogicalRect::new(0.0, 0.0, 100.0, 100.0),
        DISPLAY,
    ))))
    .await
    .unwrap();

    let chosen = renderer.colors.lock().unwrap()[0];
    assert_ne!(chosen, arin_core::contrast::DEFAULT);
    assert!(!chosen.is_blue_family(), "{chosen:?} belongs to the orb");
}

#[tokio::test]
async fn a_colour_the_client_named_is_not_second_guessed() {
    // Over a background the picker would certainly move away from.
    let (daemon, renderer) = daemon_over(arin_core::contrast::DEFAULT, config());
    let mut conn = started(daemon).await;

    let mut draw = Draw::new(DISPLAY, vec![[0.0, 0.0], [10.0, 10.0]]);
    draw.style = Some(StrokeStyle {
        width: None,
        color: Some("#123456".into()),
    });
    conn.handle(wrap(ClientMessage::Draw(draw))).await.unwrap();

    assert_eq!(
        renderer.colors.lock().unwrap()[0],
        Rgb::new(0x12, 0x34, 0x56)
    );
}

#[tokio::test]
async fn turning_the_picker_off_always_draws_the_default() {
    let config = Config {
        adaptive_color: false,
        ..config()
    };
    // A background the picker would otherwise flee.
    let (daemon, renderer) = daemon_over(arin_core::contrast::DEFAULT, config);
    let mut conn = started(daemon).await;

    conn.handle(wrap(ClientMessage::Point(Point::at(1.0, 1.0, DISPLAY))))
        .await
        .unwrap();

    assert_eq!(
        renderer.colors.lock().unwrap()[0],
        arin_core::contrast::DEFAULT
    );
}

#[tokio::test]
async fn an_unreadable_colour_falls_back_to_a_chosen_one_not_a_failure() {
    let (daemon, renderer) = daemon_over(Rgb::new(0x1E, 0x1E, 0x1E), config());
    let mut conn = started(daemon).await;

    let mut draw = Draw::new(DISPLAY, vec![[0.0, 0.0], [10.0, 10.0]]);
    draw.style = Some(StrokeStyle {
        width: None,
        color: Some("not a colour".into()),
    });
    let reply = conn.handle(wrap(ClientMessage::Draw(draw))).await.unwrap();

    assert!(matches!(reply, DaemonMessage::Ack(_)));
    assert_eq!(
        renderer.colors.lock().unwrap()[0],
        arin_core::contrast::DEFAULT
    );
}

// named positions

/// The display the fake renderer reports, so a named position has something to land on.
const FAKE_DISPLAY: [f64; 2] = [1728.0, 1117.0];

#[tokio::test]
async fn a_named_position_lands_where_it_says() {
    let (daemon, renderer) = daemon();
    let mut conn = started(daemon.clone()).await;

    conn.handle(wrap(ClientMessage::Point(Point::named("center", DISPLAY))))
        .await
        .unwrap();

    assert_eq!(renderer.drawn.lock().unwrap().len(), 1);
    assert_eq!(daemon.annotation_count(), 1);
}

/// Every name has to resolve to somewhere on the display it was sent to. A name that
/// resolved off screen would ack happily and draw nothing at all.
#[tokio::test]
async fn every_name_resolves_onto_the_display() {
    for name in Position::NAMES {
        let position = Position::parse(name).expect("a documented name must parse");
        let at = position.resolve(FAKE_DISPLAY);
        assert!(
            (0.0..=FAKE_DISPLAY[0]).contains(&at.x) && (0.0..=FAKE_DISPLAY[1]).contains(&at.y),
            "{name} resolved to {at:?}, off the display"
        );
    }
}

#[tokio::test]
async fn a_position_nobody_knows_is_refused_rather_than_guessed() {
    let (daemon, _) = daemon();
    let mut conn = started(daemon.clone()).await;

    let err = conn
        .handle(wrap(ClientMessage::Point(Point::named(
            "somewhere over there",
            DISPLAY,
        ))))
        .await
        .unwrap_err();

    assert_eq!(err.code(), ErrorCode::BadSchema);
    assert_eq!(daemon.annotation_count(), 0);
}

/// The daemon is the one that knows the geometry, so the same name on two displays of
/// different sizes has to land in different places.
#[tokio::test]
async fn a_name_resolves_against_the_display_it_was_sent_to() {
    let small = Position::parse("bottom-right")
        .unwrap()
        .resolve([800.0, 600.0]);
    let large = Position::parse("bottom-right")
        .unwrap()
        .resolve([3840.0, 2160.0]);
    assert!(large.x > small.x && large.y > small.y);
}

// pushed invalidations

/// Everything that goes away without the client asking has to reach the client. Before
/// this the daemon computed each one and dropped it on the floor, so an agent's mark
/// could expire or scroll away and it would carry on describing something that was no
/// longer on screen.
#[tokio::test]
async fn a_ttl_expiry_is_announced_to_its_owner() {
    let (daemon, _) = daemon();
    let mut listener = daemon.subscribe();
    let mut conn = started(daemon.clone()).await;

    conn.handle(wrap(ClientMessage::Point(
        Point::at(1.0, 1.0, DISPLAY).with_ttl_ms(Some(1)),
    )))
    .await
    .unwrap();
    let_it_expire().await;
    daemon.expire_annotations();

    let announced = listener.try_recv().expect("an expiry should be announced");
    assert_eq!(announced.event.reason, InvalidationReason::Ttl);
    assert_eq!(Some(&announced.session), conn.session());
}

#[tokio::test]
async fn a_scroll_is_announced_to_its_owner() {
    let (daemon, _) = daemon();
    let mut listener = daemon.subscribe();
    let mut conn = started(daemon.clone()).await;

    conn.handle(wrap(ClientMessage::Point(Point::at(1.0, 1.0, DISPLAY))))
        .await
        .unwrap();
    daemon.invalidate_display(DISPLAY, InvalidationReason::Scroll);

    let announced = listener.try_recv().expect("a scroll should be announced");
    assert_eq!(announced.event.reason, InvalidationReason::Scroll);
    assert_eq!(Some(&announced.session), conn.session());
}

#[tokio::test]
async fn a_user_clear_is_announced_to_its_owner() {
    let (daemon, _) = daemon();
    let mut listener = daemon.subscribe();
    let mut conn = started(daemon.clone()).await;

    conn.handle(wrap(ClientMessage::Point(Point::at(1.0, 1.0, DISPLAY))))
        .await
        .unwrap();
    daemon.clear_everything();

    let announced = listener.try_recv().expect("a clear should be announced");
    assert_eq!(announced.event.reason, InvalidationReason::Cleared);
    assert_eq!(Some(&announced.session), conn.session());
}

/// The privacy rule, carried into the push path. A session must not learn that another
/// session's annotation went away, for the same reason `clear` answers `not_owner` to
/// both a missing annotation and someone else's. The announcement carries the owner so
/// connections can filter, and the wire message never does.
#[tokio::test]
async fn an_announcement_names_the_owner_so_it_can_be_filtered() {
    let (daemon, _) = daemon();
    let mut listener = daemon.subscribe();

    let mut mine = started(daemon.clone()).await;
    let mut theirs = started(daemon.clone()).await;
    assert_ne!(mine.session(), theirs.session());

    mine.handle(wrap(ClientMessage::Point(Point::at(1.0, 1.0, DISPLAY))))
        .await
        .unwrap();
    theirs
        .handle(wrap(ClientMessage::Point(Point::at(2.0, 2.0, DISPLAY))))
        .await
        .unwrap();

    daemon.clear_everything();

    let first = listener.try_recv().expect("two marks, two announcements");
    let second = listener.try_recv().expect("two marks, two announcements");
    let owners = [&first.session, &second.session];

    assert!(owners.contains(&mine.session().unwrap()));
    assert!(owners.contains(&theirs.session().unwrap()));
    // And the wire message itself says nothing about who owns it.
    assert!(first.event.annotation_id.is_some());
}

/// Nothing to announce when the client asked for it. A `clear` the session sent is a
/// reply, not news, and telling it twice would have an agent believe the daemon undid
/// something behind its back.
#[tokio::test]
async fn clearing_your_own_mark_announces_nothing() {
    let (daemon, _) = daemon();
    let mut listener = daemon.subscribe();
    let mut conn = started(daemon.clone()).await;

    conn.handle(wrap(ClientMessage::Point(Point::at(1.0, 1.0, DISPLAY))))
        .await
        .unwrap();
    conn.handle(wrap(ClientMessage::Clear(Clear::all())))
        .await
        .unwrap();

    assert!(listener.try_recv().is_err(), "a self clear is not news");
}

// following content that scrolls

/// A page the test can scroll, for the marks that have to keep up with it.
///
/// Physical pixels are a quarter of logical points, which is what the daemon's own
/// downscaled capture looks like and keeps the arithmetic legible: eighty points of
/// scroll is twenty rows of frame.
struct PageCapture {
    /// How far the content has moved, in logical points. Positive is down.
    scrolled: Mutex<f64>,
    /// Logical points at the top of the display that never move, as a toolbar would not.
    frozen: f64,
    /// Changing this replaces the page outright rather than moving it.
    edition: Mutex<i32>,
    /// A rectangle drawn darker, as a hover would.
    hovered: Mutex<Option<LogicalRect>>,
}

const PAGE_SCALE: f64 = 0.25;

impl PageCapture {
    fn new() -> Self {
        Self {
            scrolled: Mutex::new(0.0),
            frozen: 0.0,
            edition: Mutex::new(0),
            hovered: Mutex::new(None),
        }
    }

    /// A page whose top band stays put while the rest of it moves.
    fn with_frozen_band(points: f64) -> Self {
        Self {
            frozen: points,
            ..Self::new()
        }
    }

    fn scroll_to(&self, points: f64) {
        *self.scrolled.lock().unwrap() = points;
    }

    fn hover(&self, over: Option<LogicalRect>) {
        *self.hovered.lock().unwrap() = over;
    }

    fn replace_page(&self) {
        *self.edition.lock().unwrap() += 1;
    }

    /// Aperiodic in both axes, so an offset can be measured and two regions told apart.
    fn ink(x: i32, y: i32, edition: i32) -> u8 {
        let mut v = (x as u32)
            .wrapping_mul(0x85EB_CA6B)
            .wrapping_add((y as u32).wrapping_mul(0xC2B2_AE35))
            .wrapping_add((edition as u32).wrapping_mul(0x27D4_EB2F));
        v ^= v >> 15;
        v = v.wrapping_mul(0x2545_F491);
        v ^= v >> 13;
        (v & 0xFF) as u8
    }
}

impl Capture for PageCapture {
    fn capture(&self, display: DisplayId) -> Result<Frame> {
        let width = (1728.0 * PAGE_SCALE) as usize;
        let height = (1117.0 * PAGE_SCALE) as usize;
        let shift = (*self.scrolled.lock().unwrap() * PAGE_SCALE).round() as i32;
        let frozen = (self.frozen * PAGE_SCALE).round() as i32;
        let edition = *self.edition.lock().unwrap();
        let hovered = *self.hovered.lock().unwrap();
        let is_hovered = |x: usize, y: usize| {
            let (x, y) = (x as f64 / PAGE_SCALE, y as f64 / PAGE_SCALE);
            hovered.is_some_and(|r| {
                (r.x..r.x + r.width).contains(&x) && (r.y..r.y + r.height).contains(&y)
            })
        };

        let mut pixels = vec![0u8; width * height * 4];
        for y in 0..height {
            // A row inside the frozen band always shows the same content. Everywhere else
            // shows whatever scrolled into it.
            let source = if (y as i32) < frozen {
                y as i32
            } else {
                y as i32 - shift
            };
            for x in 0..width {
                let mut v = Self::ink(x as i32, source, edition);
                if is_hovered(x, y) {
                    v /= 2;
                }
                let idx = (y * width + x) * 4;
                pixels[idx] = v;
                pixels[idx + 1] = v;
                pixels[idx + 2] = v;
                pixels[idx + 3] = 255;
            }
        }

        Ok(Frame {
            display,
            scale: 2.0,
            logical_size: [1728.0, 1117.0],
            width: width as u32,
            height: height as u32,
            pixels: pixels.into(),
        })
    }
}

fn daemon_on(page: Arc<PageCapture>) -> (Arc<Daemon>, Arc<FakeRenderer>) {
    let renderer = Arc::new(FakeRenderer::default());
    let daemon = Daemon::new(
        Config::with_socket_path("/tmp/arin-test.sock"),
        renderer.clone(),
        page,
    );
    (Arc::new(daemon), renderer)
}

/// Settle the watcher past the re-baselining it does after the daemon draws.
fn settle(watcher: &mut ScrollWatcher) {
    for _ in 0..3 {
        assert!(
            watcher.tick().is_empty(),
            "settling must not invalidate anything"
        );
    }
}

/// The acceptance criterion for the whole feature, driven through the real watcher.
#[tokio::test]
async fn a_scroll_carries_a_mark_with_it() {
    let page = Arc::new(PageCapture::new());
    let (daemon, renderer) = daemon_on(page.clone());
    let mut conn = started(daemon.clone()).await;

    conn.handle(wrap(ClientMessage::Highlight(Highlight::over(
        LogicalRect::new(200.0, 400.0, 340.0, 90.0),
        DISPLAY,
    ))))
    .await
    .unwrap();

    let mut watcher = ScrollWatcher::new(Arc::clone(&daemon));
    settle(&mut watcher);

    // The page moves up by eighty points, as a scroll wheel would move it.
    page.scroll_to(-80.0);
    let invalidated = watcher.tick();

    assert!(
        invalidated.is_empty(),
        "a mark that can follow the content must not be thrown away"
    );
    assert_eq!(
        daemon.annotation_count(),
        1,
        "the mark is still on screen, just somewhere else"
    );
    // Drawn twice: once when asked for, once to follow the page.
    assert_eq!(renderer.drawn.lock().unwrap().len(), 2);
    assert!(
        renderer.cleared.lock().unwrap().is_empty(),
        "following a scroll is a redraw, not a clear and a new mark"
    );
}

/// The case the display-wide measurement got wrong, and the reason it was replaced.
///
/// One mark sits on a band that never moves, as a toolbar does, and another sits in the
/// part of the page that scrolls. Measured across the whole display there is one answer
/// for both, and it is wrong for one of them whichever way it comes out. Measured around
/// each mark there are two answers, and both are right.
#[tokio::test]
async fn a_mark_on_a_band_that_did_not_move_stays_where_it_is() {
    let page = Arc::new(PageCapture::with_frozen_band(300.0));
    let (daemon, renderer) = daemon_on(page.clone());
    let mut conn = started(daemon.clone()).await;

    // In the frozen band at the top.
    let toolbar = drew(
        &mut conn,
        Highlight::over(LogicalRect::new(600.0, 60.0, 340.0, 90.0), DISPLAY),
    )
    .await;
    // Well inside the part of the page that scrolls.
    let content = drew(
        &mut conn,
        Highlight::over(LogicalRect::new(600.0, 700.0, 340.0, 90.0), DISPLAY),
    )
    .await;

    let before = daemon.capture_backend().capture(DISPLAY).unwrap();
    page.scroll_to(-80.0);
    let after = daemon.capture_backend().capture(DISPLAY).unwrap();

    let followed = daemon.follow_movement(DISPLAY, &before, &after);

    assert_eq!(
        followed.moved,
        vec![content.clone()],
        "only the mark in the scrolling part should have moved"
    );
    assert!(
        followed.invalidated.is_empty(),
        "nothing had to be thrown away, which is the whole improvement"
    );
    assert_eq!(daemon.annotation_count(), 2);
    assert_eq!(
        anchor_of(&renderer, &toolbar).y,
        60.0,
        "the mark over content that did not move must not have moved"
    );
    let moved_to = anchor_of(&renderer, &content).y;
    assert!(
        (moved_to - 620.0).abs() <= 12.0,
        "expected the content mark to follow the page up to about 620, got {moved_to}"
    );
}

#[tokio::test]
async fn a_mark_carried_off_the_display_is_dropped() {
    let page = Arc::new(PageCapture::new());
    let (daemon, _) = daemon_on(page.clone());
    let mut conn = started(daemon.clone()).await;

    conn.handle(wrap(ClientMessage::Highlight(Highlight::over(
        LogicalRect::new(200.0, 40.0, 340.0, 90.0),
        DISPLAY,
    ))))
    .await
    .unwrap();

    let before = daemon.capture_backend().capture(DISPLAY).unwrap();
    page.scroll_to(-400.0);
    let after = daemon.capture_backend().capture(DISPLAY).unwrap();
    let followed = daemon.follow_movement(DISPLAY, &before, &after);

    assert!(followed.moved.is_empty());
    assert_eq!(followed.invalidated.len(), 1);
    assert_eq!(
        followed.invalidated[0].reason,
        InvalidationReason::ContentChanged,
        "a scroll too far to measure cannot honestly be called one"
    );
    assert_eq!(daemon.annotation_count(), 0);
}

/// A white page with a few words scrolling inside a bordered pane, whose border stays put.
fn sparse_page(scrolled: i32) -> Frame {
    let (width, height) = (432usize, 279usize);
    let mut pixels = vec![250u8; width * height * 4];
    for line in 0..10 {
        for x in 60..170i32 {
            for row in 0..4 {
                let y = 15 + line * 26 + row - scrolled;
                if PageCapture::ink(x / 3, line, 0) < 50 && (79..161).contains(&y) {
                    let idx = (y as usize * width + x as usize) * 4;
                    pixels[idx..idx + 3].fill(150);
                }
            }
        }
    }
    for y in 76..164 {
        for x in 40..190 {
            if !(79..161).contains(&y) || !(43..187).contains(&x) {
                let idx = (y * width + x) * 4;
                pixels[idx..idx + 3].fill(40);
            }
        }
    }
    Frame {
        display: DISPLAY,
        scale: 2.0,
        logical_size: [1728.0, 1117.0],
        width: width as u32,
        height: height as u32,
        pixels: pixels.into(),
    }
}

/// A mark over a mostly blank page used to be left behind, because the strongest thing near
/// it was a border that had not moved.
#[tokio::test]
async fn a_mark_on_a_sparse_page_is_not_left_behind() {
    let renderer = Arc::new(FakeRenderer::default());
    let config = Config {
        adaptive_color: false,
        ..Config::with_socket_path("/tmp/arin-test.sock")
    };
    let daemon = Arc::new(Daemon::new(
        config,
        renderer.clone(),
        Arc::new(PageCapture::new()),
    ));
    let mut conn = started(daemon.clone()).await;
    let mark = LogicalRect::new(232.0, 400.0, 460.0, 160.0);
    let id = drew(&mut conn, Highlight::over(mark, DISPLAY)).await;

    let followed = daemon.follow_movement(DISPLAY, &sparse_page(0), &sparse_page(17));

    assert_eq!(followed.moved, vec![id.clone()]);
    let moved_to = anchor_of(&renderer, &id).y;
    assert!(
        (moved_to - 332.0).abs() <= 8.0,
        "expected the mark to follow its words up to about 332, got {moved_to}"
    );
}

#[tokio::test]
async fn a_hover_under_a_mark_leaves_it_up() {
    let page = Arc::new(PageCapture::new());
    let (daemon, _) = daemon_on(page.clone());
    let mut conn = started(daemon.clone()).await;
    let button = LogicalRect::new(400.0, 400.0, 240.0, 80.0);
    let id = drew(&mut conn, Highlight::over(button, DISPLAY)).await;
    let mut watcher = ScrollWatcher::new(daemon.clone());
    settle(&mut watcher);

    page.hover(Some(button));
    assert!(watcher.tick().is_empty(), "the hover dropped the mark");
    assert!(
        watcher.tick().is_empty(),
        "the mark went while the hover stayed"
    );
    page.hover(None);
    assert!(
        watcher.tick().is_empty(),
        "the mark went as the hover ended"
    );

    page.hover(Some(button));
    assert!(watcher.tick().is_empty());
    page.hover(None);
    page.replace_page();
    let gone = watcher.tick();
    assert_eq!(gone.len(), 1, "a replaced page must still drop the mark");
    assert_eq!(gone[0].annotation_id, Some(id));
    assert_eq!(gone[0].reason, InvalidationReason::ContentChanged);
}

/// The watcher does not compare frames just after the daemon draws, so a page that changed
/// then leaves two identical captures and only the record made at drawing to say so.
#[tokio::test]
async fn a_change_before_the_first_comparison_still_drops_the_mark() {
    let page = Arc::new(PageCapture::new());
    let (daemon, _) = daemon_on(page.clone());
    let mut conn = started(daemon.clone()).await;
    let button = LogicalRect::new(400.0, 400.0, 240.0, 80.0);
    drew(&mut conn, Highlight::over(button, DISPLAY)).await;

    page.hover(Some(LogicalRect::new(0.0, 0.0, 1728.0, 1117.0)));
    let now = daemon.capture_backend().capture(DISPLAY).unwrap();
    let followed = daemon.follow_movement(DISPLAY, &now, &now);

    assert_eq!(followed.invalidated.len(), 1);
}

#[tokio::test]
async fn a_mark_measured_leaving_the_display_is_dropped_as_a_scroll() {
    let page = Arc::new(PageCapture::new());
    let (daemon, _) = daemon_on(page.clone());
    let mut conn = started(daemon.clone()).await;
    drew(
        &mut conn,
        Highlight::over(LogicalRect::new(200.0, 8.0, 340.0, 40.0), DISPLAY),
    )
    .await;

    let before = daemon.capture_backend().capture(DISPLAY).unwrap();
    page.scroll_to(-72.0);
    let after = daemon.capture_backend().capture(DISPLAY).unwrap();
    let followed = daemon.follow_movement(DISPLAY, &before, &after);

    assert!(followed.moved.is_empty());
    assert_eq!(followed.invalidated.len(), 1);
    assert_eq!(followed.invalidated[0].reason, InvalidationReason::Scroll);
}

/// When nothing explains what changed, the 0.1 behaviour is what is left.
#[tokio::test]
async fn a_page_replaced_outright_still_invalidates_everything() {
    let page = Arc::new(PageCapture::new());
    let (daemon, _) = daemon_on(page.clone());
    let mut conn = started(daemon.clone()).await;

    conn.handle(wrap(ClientMessage::Point(Point::at(412.0, 88.0, DISPLAY))))
        .await
        .unwrap();
    conn.handle(wrap(ClientMessage::Highlight(Highlight::over(
        LogicalRect::new(200.0, 600.0, 340.0, 90.0),
        DISPLAY,
    ))))
    .await
    .unwrap();

    let mut listener = daemon.subscribe();
    let mut watcher = ScrollWatcher::new(Arc::clone(&daemon));
    settle(&mut watcher);

    page.replace_page();
    let invalidated = watcher.tick();

    assert_eq!(
        invalidated.len(),
        2,
        "content that changed without moving leaves nowhere honest to put a mark"
    );
    for event in &invalidated {
        assert_eq!(
            event.reason,
            InvalidationReason::ContentChanged,
            "nothing scrolled, so the client must not be told it did"
        );
        let announced = listener.try_recv().expect("each drop is announced");
        assert_eq!(announced.event.reason, InvalidationReason::ContentChanged);
    }
    assert_eq!(daemon.annotation_count(), 0);
}

/// A mark records what it was drawn over, which is what makes the check above possible.
#[tokio::test]
async fn a_positioned_mark_records_what_it_was_drawn_over() {
    let page = Arc::new(PageCapture::new());
    let (daemon, _) = daemon_on(page);
    let mut conn = started(daemon.clone()).await;

    conn.handle(wrap(ClientMessage::Highlight(Highlight::over(
        LogicalRect::new(200.0, 400.0, 340.0, 90.0),
        DISPLAY,
    ))))
    .await
    .unwrap();

    assert_eq!(daemon.annotation_count(), 1);
    // Nothing else can see inside the store, so the check is that following a scroll with
    // a frame that disagrees drops the mark. A mark with no fingerprint would survive.
    let before = daemon.capture_backend().capture(DISPLAY).unwrap();
    let elsewhere = PageCapture::new();
    elsewhere.replace_page();
    let after = elsewhere.capture(DISPLAY).unwrap();
    let followed = daemon.follow_movement(DISPLAY, &before, &after);

    assert_eq!(
        followed.invalidated.len(),
        1,
        "content replaced outright leaves nowhere honest to put the mark"
    );
}

/// Turning the colour picker off is also what turns the capture off, so there is no
/// fingerprint to check against and marks are followed on the display-wide answer alone.
#[tokio::test]
async fn without_a_capture_marks_are_followed_unverified() {
    let renderer = Arc::new(FakeRenderer::default());
    let daemon = Arc::new(Daemon::new(
        Config {
            adaptive_color: false,
            ..Config::with_socket_path("/tmp/arin-test.sock")
        },
        renderer.clone(),
        Arc::new(PageCapture::new()),
    ));
    let mut conn = started(daemon.clone()).await;

    conn.handle(wrap(ClientMessage::Highlight(Highlight::over(
        LogicalRect::new(200.0, 400.0, 340.0, 90.0),
        DISPLAY,
    ))))
    .await
    .unwrap();

    let page = PageCapture::new();
    let before = page.capture(DISPLAY).unwrap();
    page.scroll_to(-60.0);
    let after = page.capture(DISPLAY).unwrap();
    let followed = daemon.follow_movement(DISPLAY, &before, &after);

    assert_eq!(
        followed.moved.len(),
        1,
        "with nothing recorded to check against, the measurement is all there is"
    );
    assert!(followed.invalidated.is_empty());
}

/// The overflow path has been there since 0.1 and had never been reached. A client that
/// stops reading has to lose the oldest notifications and be told that it did, rather
/// than backing the daemon up behind it.
#[tokio::test]
async fn a_client_that_stops_reading_loses_the_oldest_and_is_told() {
    // Comfortably past the backlog, which is 256.
    const MARKS: usize = 300;

    // The per-session cap is lifted here rather than the default being raised, because the
    // two limits are the same size on purpose: 256 marks from one session is already far
    // past anything real, so a single session cannot overflow the backlog by drawing. This
    // is deliberately reaching a path that a well behaved client cannot.
    let daemon = Arc::new(Daemon::new(
        Config {
            max_annotations_per_session: MARKS,
            ..Config::with_socket_path("/tmp/arin-test.sock")
        },
        Arc::new(FakeRenderer::default()),
        Arc::new(FakeCapture),
    ));
    let mut conn = started(daemon.clone()).await;
    // Subscribed and then deliberately never drained.
    let mut listener = daemon.subscribe();
    for i in 0..MARKS {
        conn.handle(wrap(ClientMessage::Highlight(Highlight::over(
            LogicalRect::new(i as f64, 1.0, 10.0, 10.0),
            DISPLAY,
        ))))
        .await
        .unwrap();
    }
    assert_eq!(daemon.annotation_count(), MARKS);

    // One announcement per mark, all of them with nobody listening.
    daemon.clear_everything();

    let missed = match listener.try_recv() {
        Err(tokio::sync::broadcast::error::TryRecvError::Lagged(missed)) => missed,
        other => panic!("a receiver past the backlog must be told it overran, got {other:?}"),
    };
    assert!(
        missed > 0,
        "the overflow has to say how much went past, not merely that some did"
    );

    // And the subscription still works afterwards. Losing the oldest is the documented
    // behaviour; going permanently deaf is not.
    assert!(
        listener.try_recv().is_ok(),
        "a lagged receiver keeps receiving from wherever it caught up to"
    );
}

/// Send a drawing message and hand back the id it was given.
async fn drew(conn: &mut Connection, highlight: Highlight) -> AnnotationId {
    let reply = conn
        .handle(wrap(ClientMessage::Highlight(highlight)))
        .await
        .expect("the mark is accepted");
    let DaemonMessage::Ack(ack) = reply else {
        panic!("expected an ack, got {reply:?}");
    };
    ack.annotation_id.expect("a drawing ack carries an id")
}

/// Where a mark's anchor sat the last time it was drawn.
fn anchor_of(renderer: &FakeRenderer, id: &AnnotationId) -> LogicalRect {
    renderer
        .anchors
        .lock()
        .unwrap()
        .get(id)
        .copied()
        .expect("the mark has been drawn at least once")
}

// the capability split

/// The finding this whole gate exists for. A client with no screen access of its own can
/// ask the daemon what is on screen, and the daemon holds the Screen Recording grant.
#[tokio::test]
async fn grounding_is_refused_until_the_user_allows_it() {
    let approver = FakeApprover::new(Decision::Deny);
    let mut conn = started(asking(approver.clone())).await;

    let error = conn
        .handle(wrap(ClientMessage::Point(Point::query(
            "the row showing the account balance",
            DISPLAY,
        ))))
        .await
        .unwrap_err();

    assert_eq!(error.code(), ErrorCode::NotPermitted);
    assert_eq!(
        approver.times_asked(),
        1,
        "the user has to actually be asked"
    );
}

/// The other half of the split, and the reason drawing is not gated: a same-uid process
/// could open its own window and draw anyway, so gating it costs a setup step and buys
/// nothing. A daemon that refuses grounding must still draw.
#[tokio::test]
async fn drawing_is_never_gated_even_when_grounding_is_refused() {
    let approver = FakeApprover::new(Decision::Deny);
    let mut conn = started(asking(approver.clone())).await;

    for message in [
        ClientMessage::Point(Point::at(412.0, 88.0, DISPLAY)),
        ClientMessage::Highlight(Highlight::over(
            LogicalRect::new(10.0, 10.0, 100.0, 40.0),
            DISPLAY,
        )),
    ] {
        conn.handle(wrap(message))
            .await
            .expect("drawing is not a privilege and must not be gated");
    }
    assert_eq!(
        approver.times_asked(),
        0,
        "drawing must not put a consent prompt in front of anyone"
    );
}

#[tokio::test]
async fn an_allowed_query_grounds() {
    let approver = FakeApprover::new(Decision::Once);
    let mut conn = started(asking(approver.clone())).await;

    let reply = conn
        .handle(wrap(ClientMessage::Point(Point::query(
            "the Submit button",
            DISPLAY,
        ))))
        .await
        .expect("the user said yes");

    let DaemonMessage::Ack(ack) = reply else {
        panic!("expected an ack, got {reply:?}");
    };
    assert_eq!(ack.confidence, Some(0.94));
}

/// Allowing once means once. Treating it as a window would silently widen what somebody
/// agreed to, which is the failure mode a consent prompt cannot afford.
#[tokio::test]
async fn allowing_once_asks_again_next_time() {
    let approver = FakeApprover::new(Decision::Once);
    let mut conn = started(asking(approver.clone())).await;

    for _ in 0..3 {
        conn.handle(wrap(ClientMessage::Point(Point::query("a thing", DISPLAY))))
            .await
            .expect("allowed each time");
    }
    assert_eq!(approver.times_asked(), 3);
}

/// The shape that makes this usable at all. Every CLI command is a new session, so an
/// approval that did not outlive one would mean a prompt per command, and a control people
/// turn off is worse than a weaker one they leave on.
#[tokio::test]
async fn a_granted_window_covers_later_requests_and_survives_a_new_session() {
    let approver = FakeApprover::new(Decision::For(std::time::Duration::from_secs(3600)));
    let daemon = asking(approver.clone());

    let mut first = started(daemon.clone()).await;
    first
        .handle(wrap(ClientMessage::Point(Point::query("a thing", DISPLAY))))
        .await
        .expect("the user granted an hour");

    // A different connection, a different session, the same daemon. This is what a second
    // `arin point "..."` looks like from here.
    let mut second = started(daemon.clone()).await;
    second
        .handle(wrap(ClientMessage::Point(Point::query(
            "another thing",
            DISPLAY,
        ))))
        .await
        .expect("still inside the window");

    assert_eq!(
        approver.times_asked(),
        1,
        "a granted window must not re-prompt, or nobody will leave it on"
    );
    assert!(daemon.grounding_grant().is_some());
}

/// The user's route out. Granting an hour has to be a decision they can take back rather
/// than one they have to wait out, which is what the menu bar item is for.
#[tokio::test]
async fn a_grant_can_be_revoked_and_then_the_user_is_asked_again() {
    let approver = FakeApprover::new(Decision::For(std::time::Duration::from_secs(3600)));
    let daemon = asking(approver.clone());
    let mut conn = started(daemon.clone()).await;

    conn.handle(wrap(ClientMessage::Point(Point::query("a thing", DISPLAY))))
        .await
        .unwrap();
    assert_eq!(approver.times_asked(), 1);

    assert!(daemon.revoke_grounding());
    assert!(daemon.grounding_grant().is_none());
    assert!(!daemon.revoke_grounding(), "revoking twice reports nothing");

    conn.handle(wrap(ClientMessage::Point(Point::query("a thing", DISPLAY))))
        .await
        .unwrap();
    assert_eq!(
        approver.times_asked(),
        2,
        "the window is gone, so ask again"
    );
}

/// A gate that opens when nobody is watching is not a gate. This is the case that matters
/// most, because it is what a daemon started by a script looks like.
#[tokio::test]
async fn a_daemon_with_nobody_to_ask_refuses_rather_than_assuming_yes() {
    let daemon = Arc::new(
        Daemon::new(
            Config {
                grounding: Consent::Ask,
                ..Config::with_socket_path("/tmp/arin-test.sock")
            },
            Arc::new(FakeRenderer::default()),
            Arc::new(FakeCapture),
        )
        .with_resolver(Arc::new(FakeResolver { confidence: 0.94 })),
    );
    let mut conn = started(daemon).await;

    let error = conn
        .handle(wrap(ClientMessage::Point(Point::query("a thing", DISPLAY))))
        .await
        .unwrap_err();
    assert_eq!(error.code(), ErrorCode::NotPermitted);
    assert!(
        error.to_string().contains("--grounding-consent always"),
        "the refusal has to say how to allow it, got {error}"
    );
}

/// `never` and "no resolver configured" are different states and a client can do something
/// about exactly one of them, so they must not report the same code.
#[tokio::test]
async fn a_refusal_is_distinguishable_from_having_no_resolver() {
    let refusing = Arc::new(
        Daemon::new(
            Config {
                grounding: Consent::Never,
                ..Config::with_socket_path("/tmp/arin-test.sock")
            },
            Arc::new(FakeRenderer::default()),
            Arc::new(FakeCapture),
        )
        .with_resolver(Arc::new(FakeResolver { confidence: 0.94 })),
    );
    let mut conn = started(refusing).await;
    let refused = conn
        .handle(wrap(ClientMessage::Point(Point::query("a thing", DISPLAY))))
        .await
        .unwrap_err();
    assert_eq!(refused.code(), ErrorCode::NotPermitted);

    // Whereas a daemon with no resolver at all still says so.
    let (bare, _) = daemon();
    let mut conn = started(bare).await;
    let missing = conn
        .handle(wrap(ClientMessage::Point(Point::query("a thing", DISPLAY))))
        .await
        .unwrap_err();
    assert_eq!(missing.code(), ErrorCode::NoResolver);
}

/// The ordering the finding turns on. Grounding is a privilege because it makes Arin read
/// the screen, so a refused request must not have read it already.
#[tokio::test]
async fn a_refused_request_never_captures_the_screen() {
    let approver = FakeApprover::new(Decision::Deny);
    let capture = Arc::new(CountingCapture::default());
    let daemon = Arc::new(
        Daemon::new(
            Config {
                grounding: Consent::Ask,
                // Off, so the only thing that could take a frame is the resolve itself.
                adaptive_color: false,
                ..Config::with_socket_path("/tmp/arin-test.sock")
            },
            Arc::new(FakeRenderer::default()),
            capture.clone(),
        )
        .with_resolver(Arc::new(FakeResolver { confidence: 0.94 }))
        .with_approver(approver),
    );
    let mut conn = started(daemon).await;

    conn.handle(wrap(ClientMessage::Point(Point::query(
        "the row showing the account balance",
        DISPLAY,
    ))))
    .await
    .unwrap_err();

    assert_eq!(
        capture.count(),
        0,
        "the screen was read for a request the user refused"
    );
}

/// A bound on how much of the screen one client can paper over. A nuisance rather than a
/// hole, since the clear affordance and the TTL sweep both belong to the user, but cheap to
/// bound and awkward to explain afterwards.
#[tokio::test]
async fn a_session_cannot_hold_unlimited_annotations() {
    let renderer = Arc::new(FakeRenderer::default());
    let daemon = Arc::new(Daemon::new(
        Config {
            max_annotations_per_session: 3,
            ..Config::with_socket_path("/tmp/arin-test.sock")
        },
        renderer.clone(),
        Arc::new(FakeCapture),
    ));
    let mut conn = started(daemon.clone()).await;

    for _ in 0..3 {
        conn.handle(wrap(ClientMessage::Point(Point::at(1.0, 1.0, DISPLAY))))
            .await
            .expect("inside the allowance");
    }

    let error = conn
        .handle(wrap(ClientMessage::Point(Point::at(1.0, 1.0, DISPLAY))))
        .await
        .unwrap_err();
    assert!(error.to_string().contains("limit"), "got {error}");

    // Refused before the renderer was asked, so nothing was drawn and then forgotten.
    assert_eq!(renderer.drawn.lock().unwrap().len(), 3);
    assert_eq!(daemon.annotation_count(), 3);

    // And clearing makes room again, which is what the message tells the client to do.
    conn.handle(wrap(ClientMessage::Clear(Clear::all())))
        .await
        .unwrap();
    conn.handle(wrap(ClientMessage::Point(Point::at(1.0, 1.0, DISPLAY))))
        .await
        .expect("room was made");
}

/// Per session, so one runaway client cannot refuse marks to a well behaved one that
/// happens to share a daemon.
#[tokio::test]
async fn one_session_filling_up_does_not_refuse_another() {
    let daemon = Arc::new(Daemon::new(
        Config {
            max_annotations_per_session: 2,
            ..Config::with_socket_path("/tmp/arin-test.sock")
        },
        Arc::new(FakeRenderer::default()),
        Arc::new(FakeCapture),
    ));

    let mut greedy = started(daemon.clone()).await;
    for _ in 0..2 {
        greedy
            .handle(wrap(ClientMessage::Point(Point::at(1.0, 1.0, DISPLAY))))
            .await
            .unwrap();
    }
    assert!(
        greedy
            .handle(wrap(ClientMessage::Point(Point::at(1.0, 1.0, DISPLAY))))
            .await
            .is_err()
    );

    let mut polite = started(daemon.clone()).await;
    polite
        .handle(wrap(ClientMessage::Point(Point::at(1.0, 1.0, DISPLAY))))
        .await
        .expect("another session's allowance is its own");
}

// activation

/// Records what it was asked to bring forward, and answers however the test wants.
struct FakeFocus {
    asked: Mutex<Vec<String>>,
    answer: Mutex<std::result::Result<Activated, String>>,
}

impl FakeFocus {
    fn new() -> Self {
        Self {
            asked: Mutex::new(Vec::new()),
            answer: Mutex::new(Ok(Activated {
                app: "Slack".into(),
                bundle_id: Some("com.tinyspeck.slackmacgap".into()),
                profile: None,
            })),
        }
    }

    fn failing(reason: &str) -> Self {
        let focus = Self::new();
        *focus.answer.lock().unwrap() = Err(reason.to_owned());
        focus
    }
}

impl arin_core::Focus for FakeFocus {
    fn activate(&self, app: &str) -> Result<Activated> {
        self.asked.lock().unwrap().push(app.to_owned());
        match &*self.answer.lock().unwrap() {
            Ok(activated) => Ok(activated.clone()),
            Err(reason) => Err(Error::Capture(reason.clone())),
        }
    }
}

/// A daemon that can activate, and is allowed to.
fn daemon_that_activates(focus: Arc<FakeFocus>) -> Arc<Daemon> {
    let mut config = config();
    config.allow_activation = true;
    Arc::new(
        Daemon::new(
            config,
            Arc::new(FakeRenderer::default()),
            Arc::new(FakeCapture),
        )
        .with_focus(focus),
    )
}

/// The default. Nobody gets to rearrange the user's screen because they connected.
#[tokio::test(start_paused = true)]
async fn activation_is_off_until_it_is_switched_on() {
    let focus = Arc::new(FakeFocus::new());
    let daemon = Arc::new(
        Daemon::new(
            config(),
            Arc::new(FakeRenderer::default()),
            Arc::new(FakeCapture),
        )
        .with_focus(focus.clone()),
    );
    let mut conn = started(daemon).await;

    let error = conn
        .handle(wrap(ClientMessage::Focus(Focus {
            app: "Slack".into(),
        })))
        .await
        .expect_err("a daemon nobody switched this on for refuses");

    assert_eq!(error.code(), ErrorCode::NotPermitted);
    assert!(
        error.to_string().contains("--allow-activation"),
        "a refusal has to say how to stop being refused, got {error}"
    );
    assert!(
        focus.asked.lock().unwrap().is_empty(),
        "the switch is checked before the backend is reached, not after"
    );
}

/// Switched on with nothing to do it with is a different problem from switched off, and
/// leads somewhere different: one is a flag, the other is a build.
#[tokio::test(start_paused = true)]
async fn a_build_with_no_focus_backend_says_so() {
    let mut config = config();
    config.allow_activation = true;
    let daemon = Arc::new(Daemon::new(
        config,
        Arc::new(FakeRenderer::default()),
        Arc::new(FakeCapture),
    ));
    let mut conn = started(daemon).await;

    let error = conn
        .handle(wrap(ClientMessage::Focus(Focus {
            app: "Slack".into(),
        })))
        .await
        .expect_err("nothing is wired up");

    assert_eq!(error.code(), ErrorCode::NotPermitted);
    assert!(error.to_string().contains("no way"), "got {error}");
}

#[tokio::test(start_paused = true)]
async fn activating_reports_what_actually_came_forward() {
    let focus = Arc::new(FakeFocus::new());
    let mut conn = started(daemon_that_activates(focus.clone())).await;

    // Loosely named on the way in, which is the case the ack exists for.
    let reply = conn
        .handle(wrap(ClientMessage::Focus(Focus {
            app: "slack".into(),
        })))
        .await
        .expect("activation is switched on and wired up");

    let DaemonMessage::Ack(ack) = reply else {
        panic!("wrong reply: {reply:?}");
    };
    let activated = ack.activated.expect("a focus ack says what it moved");
    assert_eq!(activated.app, "Slack", "the daemon reports the real name");
    assert_eq!(
        ack.annotation_id, None,
        "nothing was drawn, so there is nothing to clear later"
    );
    assert_eq!(focus.asked.lock().unwrap().as_slice(), ["slack"]);
}

/// The likeliest failure is a name nobody has open, and the client needs its own word
/// back to see what was read.
#[tokio::test(start_paused = true)]
async fn a_backend_that_cannot_find_the_app_says_what_was_asked_for() {
    let focus = Arc::new(FakeFocus::failing("no application of that name is open"));
    let mut conn = started(daemon_that_activates(focus)).await;

    let error = conn
        .handle(wrap(ClientMessage::Focus(Focus { app: "Slak".into() })))
        .await
        .expect_err("the backend refused");

    assert_eq!(
        error.code(),
        ErrorCode::ResolveFailed,
        "could not find it is not the same as would not do it"
    );
    let said = error.to_string();
    assert!(said.contains("Slak"), "got {said}");
    assert!(
        said.contains("no application of that name is open"),
        "got {said}"
    );
}

/// Not for permission, which activation does not have. A client that never said who it
/// was should not be moving what the user is looking at.
#[tokio::test(start_paused = true)]
async fn activation_needs_a_session_like_everything_else() {
    let focus = Arc::new(FakeFocus::new());
    let mut conn = Connection::new(daemon_that_activates(focus.clone()));

    let error = conn
        .handle(wrap(ClientMessage::Focus(Focus {
            app: "Slack".into(),
        })))
        .await
        .expect_err("no session was started");

    assert_eq!(error.code(), ErrorCode::BadSchema);
    assert!(focus.asked.lock().unwrap().is_empty());
}

/// An empty name never reaches the backend, because there is nothing there to match and
/// a backend asked to find "" would be free to pick anything.
#[tokio::test(start_paused = true)]
async fn a_blank_application_name_is_refused_before_anything_moves() {
    let focus = Arc::new(FakeFocus::new());
    let mut conn = started(daemon_that_activates(focus.clone())).await;

    assert!(
        conn.handle(wrap(ClientMessage::Focus(Focus { app: "   ".into() })))
            .await
            .is_err()
    );
    assert!(focus.asked.lock().unwrap().is_empty());
}

// how a region is outlined

const REGION: LogicalRect = LogicalRect::new(600.0, 300.0, 340.0, 90.0);

/// The loop a sketched highlight was drawn with.
async fn outline_of(style: MarkStyle) -> (Option<Vec<LogicalPoint>>, LogicalRect) {
    let (daemon, renderer) = daemon_with(Config {
        mark_style: style,
        ..Config::with_socket_path("/tmp/arin-test.sock")
    });
    let mut conn = started(daemon).await;
    conn.handle(wrap(ClientMessage::Highlight(Highlight::over(
        REGION, DISPLAY,
    ))))
    .await
    .unwrap();

    let kinds = renderer.kinds.lock().unwrap();
    let AnnotationKind::Highlight { path, .. } = kinds.first().expect("a highlight was drawn")
    else {
        panic!("a highlight arrived as something else");
    };
    let anchor = renderer.anchors.lock().unwrap().values().copied().next();
    (path.clone(), anchor.expect("the mark was anchored"))
}

/// The default. A renderer is handed the loop rather than the rect, so it never has to
/// know how a circled region is shaped.
#[tokio::test]
async fn a_sketched_highlight_reaches_the_renderer_as_a_loop() {
    let (path, _) = outline_of(MarkStyle::Sketch).await;
    let path = path.expect("a sketched highlight carries its loop");

    assert!(
        path.len() > 8,
        "a loop needs enough vertices to read as one"
    );
    let ink = LogicalRect::containing(&path);
    assert!(ink.x < REGION.x, "the loop cuts into what it circles");
    assert!(ink.y < REGION.y);
    assert!(ink.x + ink.width > REGION.x + REGION.width);
    assert!(ink.y + ink.height > REGION.y + REGION.height);
}

/// The rectangle a renderer can draw from the anchor alone, so nothing is sent for it.
#[tokio::test]
async fn a_ruled_highlight_reaches_the_renderer_as_its_anchor() {
    let (path, anchor) = outline_of(MarkStyle::Ruled).await;
    assert_eq!(path, None);
    assert_eq!(anchor, REGION);
}

/// The loop is drawn outside the region, and the anchor stays the region regardless. It
/// is what the mark is about, what a caption is placed against, and what the scroll check
/// reads to decide the mark is still on the thing it was put on.
#[tokio::test]
async fn a_sketched_highlight_is_still_anchored_to_the_region_it_circles() {
    let (path, anchor) = outline_of(MarkStyle::Sketch).await;
    assert_eq!(anchor, REGION);
    assert_ne!(LogicalRect::containing(&path.unwrap()), REGION);
}

// drawing on

fn line(from: [f64; 2], to: [f64; 2]) -> ClientMessage {
    ClientMessage::Draw(Draw::new(DISPLAY, vec![from, to]))
}

/// One orb, so a second mark waits for the first to be finished before its ink starts.
#[tokio::test]
async fn a_mark_sent_during_another_waits_for_the_orb() {
    let (daemon, _) = daemon();
    let mut conn = started(daemon).await;

    let first = ack(conn
        .handle(wrap(line([0.0, 0.0], [400.0, 0.0])))
        .await
        .unwrap());
    let second = ack(conn
        .handle(wrap(line([0.0, 50.0], [400.0, 50.0])))
        .await
        .unwrap());

    assert_eq!(first.starts_in_ms, Some(0));
    let first_reveal = first.reveal_ms.expect("a path is drawn on");
    assert!(first_reveal > 0);
    let waited = second.starts_in_ms.expect("timed");
    assert!(
        waited + 5 >= first_reveal && waited <= first_reveal,
        "waited {waited} ms behind a reveal of {first_reveal} ms"
    );
}

/// The limit on waiting is what keeps a burst of marks from holding the screen up.
#[tokio::test]
async fn a_mark_that_would_wait_too_long_is_drawn_at_once() {
    let (daemon, renderer) = daemon();
    let mut conn = started(daemon).await;

    let mut last = None;
    for row in 0..12 {
        let y = f64::from(row) * 20.0;
        last = Some(ack(conn
            .handle(wrap(line([0.0, y], [1500.0, y])))
            .await
            .unwrap()));
    }

    let last = last.unwrap();
    assert_eq!(last.starts_in_ms, None, "drawn at once rather than queued");
    assert_eq!(last.reveal_ms, None);
    let kinds = renderer.drawn.lock().unwrap().len();
    assert_eq!(kinds, 12, "every mark still reached the screen");
}

/// Clearing a mark still being drawn frees the orb for the next one.
#[tokio::test]
async fn clearing_a_mark_mid_reveal_frees_the_orb() {
    let (daemon, _) = daemon();
    let mut conn = started(daemon).await;

    let first = ack(conn
        .handle(wrap(line([0.0, 0.0], [900.0, 0.0])))
        .await
        .unwrap());
    conn.handle(wrap(ClientMessage::Clear(Clear::one(
        first.annotation_id.unwrap(),
    ))))
    .await
    .unwrap();
    let next = ack(conn
        .handle(wrap(line([0.0, 50.0], [90.0, 50.0])))
        .await
        .unwrap());
    assert_eq!(next.starts_in_ms, Some(0));
}

/// A ruled rectangle is placed against a straightedge, so it appears at once.
#[tokio::test]
async fn a_ruled_highlight_is_not_drawn_on() {
    let (daemon, _) = daemon_with(Config {
        mark_style: MarkStyle::Ruled,
        ..Config::with_socket_path("/tmp/arin-test.sock")
    });
    let mut conn = started(daemon).await;
    let reply = ack(conn
        .handle(wrap(ClientMessage::Highlight(Highlight::over(
            LogicalRect::new(100.0, 100.0, 200.0, 40.0),
            DISPLAY,
        ))))
        .await
        .unwrap());
    assert_eq!(reply.reveal_ms, None);
}

/// A sketched loop is drawn on, and the stored reveal follows a scroll with its ink.
#[tokio::test]
async fn a_sketched_loop_is_drawn_on() {
    let (daemon, _) = daemon();
    let mut conn = started(daemon).await;
    let reply = ack(conn
        .handle(wrap(ClientMessage::Highlight(Highlight::over(
            LogicalRect::new(100.0, 100.0, 200.0, 40.0),
            DISPLAY,
        ))))
        .await
        .unwrap());
    assert!(reply.reveal_ms.unwrap() >= 200);
}

// ttl ceiling

fn ttl_config(default_ttl: Option<u64>, max_ttl: Option<u64>) -> Config {
    Config {
        default_ttl: default_ttl.map(std::time::Duration::from_millis),
        max_ttl: max_ttl.map(std::time::Duration::from_millis),
        mark_style: MarkStyle::Ruled,
        ..Config::with_socket_path("/tmp/arin-test.sock")
    }
}

/// The connection is handed back because dropping it ends the session and its marks.
async fn highlight_with_ttl(daemon: Arc<Daemon>, ttl_ms: Option<u64>) -> Connection {
    let mut conn = started(daemon).await;
    let mut highlight = Highlight::over(LogicalRect::new(0.0, 0.0, 10.0, 10.0), DISPLAY);
    highlight.ttl_ms = ttl_ms;
    conn.handle(wrap(ClientMessage::Highlight(highlight)))
        .await
        .unwrap();
    conn
}

/// A default fills in for a client that asked for nothing, and only for that client.
#[tokio::test]
async fn a_client_may_ask_for_longer_than_the_default() {
    let (daemon, _) = daemon_with(ttl_config(Some(1), None));
    let _conn = highlight_with_ttl(daemon.clone(), Some(60_000)).await;
    let_it_expire().await;
    assert_eq!(daemon.expire_annotations().len(), 0);
}

/// The ceiling clips a client asking for more than it.
#[tokio::test]
async fn the_ceiling_clips_a_longer_ttl() {
    let (daemon, _) = daemon_with(ttl_config(None, Some(1)));
    let _conn = highlight_with_ttl(daemon.clone(), Some(60_000)).await;
    let_it_expire().await;
    assert_eq!(daemon.expire_annotations().len(), 1);
}

/// A mark that asked for no expiry still lives no longer than the ceiling.
#[tokio::test]
async fn the_ceiling_applies_to_a_mark_with_no_ttl() {
    let (daemon, _) = daemon_with(ttl_config(None, Some(1)));
    let _conn = highlight_with_ttl(daemon.clone(), None).await;
    let_it_expire().await;
    assert_eq!(daemon.expire_annotations().len(), 1);
}

/// A shorter ttl than the ceiling is left as asked.
#[tokio::test]
async fn the_ceiling_leaves_a_shorter_ttl_alone() {
    let (daemon, _) = daemon_with(ttl_config(None, Some(60_000)));
    let _conn = highlight_with_ttl(daemon.clone(), Some(1)).await;
    let_it_expire().await;
    assert_eq!(daemon.expire_annotations().len(), 1);
}

// writing by hand

fn last_kind(renderer: &FakeRenderer) -> AnnotationKind {
    renderer.kinds.lock().unwrap().last().cloned().unwrap()
}

fn note(text: &str) -> ClientMessage {
    ClientMessage::Textbox(Textbox::new(
        Anchor::new(LogicalRect::new(100.0, 100.0, 420.0, 90.0), DISPLAY),
        text,
    ))
}

/// Short text in a text box is written by hand, and the ack says how long that takes.
#[tokio::test]
async fn a_short_note_is_written_by_hand() {
    let (daemon, renderer) = daemon();
    let mut conn = started(daemon).await;
    let reply = ack(conn.handle(wrap(note("Click Save first"))).await.unwrap());

    let AnnotationKind::Textbox { writing, .. } = last_kind(&renderer) else {
        panic!("a text box was drawn");
    };
    let writing = writing.expect("written");
    assert_eq!(writing.letters, 14);
    assert!(reply.reveal_ms.unwrap() >= 14 * 75);
}

/// A paragraph is typeset, because writing it would be slow to appear and slower to read.
#[tokio::test]
async fn a_long_note_is_typeset() {
    let (daemon, renderer) = daemon();
    let mut conn = started(daemon).await;
    let reply = ack(conn
        .handle(wrap(note(
            "This paragraph explains the counterargument at length.",
        )))
        .await
        .unwrap());

    let AnnotationKind::Textbox { writing, .. } = last_kind(&renderer) else {
        panic!("a text box was drawn");
    };
    assert!(writing.is_none());
    assert_eq!(reply.reveal_ms, None);
}

/// Text the hand has no letters for is typeset whole rather than written in part.
#[tokio::test]
async fn text_in_a_script_the_hand_cannot_write_is_typeset() {
    let (daemon, renderer) = daemon();
    let mut conn = started(daemon).await;
    conn.handle(wrap(note("保存してください"))).await.unwrap();
    let AnnotationKind::Textbox { writing, .. } = last_kind(&renderer) else {
        panic!("a text box was drawn");
    };
    assert!(writing.is_none());
}

/// The ruled style is typeset throughout, as it always was.
#[tokio::test]
async fn the_ruled_style_typesets_text() {
    let (daemon, renderer) = daemon_with(Config {
        mark_style: MarkStyle::Ruled,
        ..Config::with_socket_path("/tmp/arin-test.sock")
    });
    let mut conn = started(daemon).await;
    conn.handle(wrap(note("Click Save first"))).await.unwrap();
    let AnnotationKind::Textbox { writing, .. } = last_kind(&renderer) else {
        panic!("a text box was drawn");
    };
    assert!(writing.is_none());
}

/// A point's caption is written after the orb has had time to land.
#[tokio::test]
async fn a_point_writes_its_caption_after_landing() {
    let (daemon, renderer) = daemon();
    let mut conn = started(daemon).await;
    let mut point = Point::at(400.0, 300.0, DISPLAY);
    point.label = Some("Save".into());
    let reply = ack(conn
        .handle(wrap(ClientMessage::Point(point)))
        .await
        .unwrap());

    let AnnotationKind::Point { writing, .. } = last_kind(&renderer) else {
        panic!("a point was drawn");
    };
    let writing = writing.expect("written beside the orb");
    assert!(writing.bounds.x > 400.0);
    assert!(reply.reveal_ms.unwrap() >= 550 + 4 * 75);
}

/// Text that would wait too long for the orb is typeset, since it would appear whole.
#[tokio::test]
async fn text_that_would_wait_too_long_is_typeset() {
    let (daemon, renderer) = daemon();
    let mut conn = started(daemon).await;
    for row in 0..8 {
        let y = f64::from(row) * 20.0;
        conn.handle(wrap(line([0.0, y], [1500.0, y])))
            .await
            .unwrap();
    }
    let reply = ack(conn.handle(wrap(note("Click Save first"))).await.unwrap());
    assert_eq!(reply.reveal_ms, None);
    let AnnotationKind::Textbox { writing, .. } = last_kind(&renderer) else {
        panic!("a text box was drawn");
    };
    assert!(writing.is_none());
}
