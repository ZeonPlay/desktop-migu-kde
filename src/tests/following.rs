//! Between two drawings she keeps her pose, but not her distance from a moving
//! window or hand.
use super::*;

/// Where the middle of her face is on screen.
fn face(p: &Pet) -> Vec2 {
    let points = &p.drawing.points[rig().parts[rig::FACE].vertices.clone()];
    let sum: glam::Vec3 = points.iter().sum();
    p.drawing
        .screen_point((sum / points.len() as f32).truncate())
}

#[test]
fn mouse_shake_calls_stay_off_after_pointer_loss_and_can_be_reenabled() {
    let mut p = pet();
    let goal = Vec2::new(1.48, 1.52);
    p.set_mouse_shake_calls(false);
    p.cancel();
    for (i, x) in [0., 0.25, -0.25, 0.25, -0.25, 0.25, 0.]
        .into_iter()
        .enumerate()
    {
        p.moved(rig(), goal + Vec2::X * x, i as f32 * 0.11);
        assert!(!p.brain.chase_active);
    }
    assert_eq!(p.brain.pointer, Some(goal));
    p.set_mouse_shake_calls(true);
    wave(&mut p, goal);
}

#[test]
fn disabling_mouse_shake_calls_discards_partial_remote_strokes() {
    let mut p = pet();
    let target = Vec2::new(p.brain.edge(), 1.48);
    let mut t = 1.;
    for direction in [1., -1., 1., -1., 1.] {
        p.moved_remote(rig(), target, Vec2::X * direction * 100., t);
        t += 0.1;
    }
    assert!(!p.brain.chase_active);

    p.set_mouse_shake_calls(false);
    p.set_mouse_shake_calls(true);
    // A single new reversal must not complete a gesture started before disabling.
    p.moved_remote(rig(), target, -Vec2::X * 100., t);
    assert!(!p.brain.chase_active);

    for enabled in [false, true] {
        p.set_mouse_shake_calls(enabled);
        for direction in [1., -1., 1., -1., 1., -1.] {
            t += 0.1;
            p.moved_remote(rig(), target, Vec2::X * direction * 100., t);
        }
        assert_eq!(p.brain.chase_active, enabled);
    }
}

#[test]
fn disabling_mouse_shake_calls_stops_an_active_chase_without_releasing_a_grip() {
    let r = rig();
    let mut p = pet();
    wave(&mut p, Vec2::new(1.48, 1.52));
    for _ in 0..40 {
        if p.brain.act == Chase {
            break;
        }
        p.step(r);
    }
    assert_eq!(p.brain.act, Chase);
    p.set_mouse_shake_calls(false);
    steps(&mut p, 5);
    assert!(!p.brain.chase_active);
    assert!(!matches!(p.brain.act, Notice | Chase));

    let mut p = pet();
    let grip = grab_tie(&mut p);
    p.moved(r, grip + Vec2::Y * 0.7, 0.2);
    steps(&mut p, 10);
    assert_eq!(p.brain.act, Hold);
    p.set_mouse_shake_calls(false);
    assert_eq!(p.brain.act, Hold);
}

#[test]
fn a_moving_window_carries_the_current_drawing_without_a_jump_at_the_next() {
    let r = rig();
    let mut p = pet();
    let sill = ledge(7, -1.3, 1.1, 0.74);
    p.brain.set_ledges(vec![sill], 1.);
    let grip = grab_tie(&mut p);
    p.moved(r, grip + Vec2::Y * 1.34, 0.2);
    steps(&mut p, 14);
    p.button(r, false, 0.92);
    steps(&mut p, 60);
    let (_, from) = p.brain.seat().expect("on the window");
    let (shown, frame) = (face(&p), p.frame);
    let by = Vec2::new(0.05, 0.02);
    p.brain.set_ledges(
        vec![ledges::Ledge {
            anchor: sill.anchor + by.x,
            left: sill.left + by.x,
            right: sill.right + by.x,
            y: sill.y + by.y,
            ..sill
        }],
        1.,
    );
    let (id, to) = p.brain.seat().unwrap();
    assert_eq!(id, sill.id);
    assert!((to - from).distance(by) < 1e-5);
    p.ride(to - from);
    assert_eq!(p.frame, frame, "the pose waits for its turn");
    assert!((face(&p) - shown).distance(by) < 1e-5);
    p.step(r);
    // Only her own small movements may be left.
    assert!((face(&p) - shown).distance(by) < 0.03, "carried twice");
}

#[test]
fn the_held_point_stays_under_the_hand_between_drawings() {
    let r = rig();
    let mut p = pet();
    let grip = grab_tie(&mut p);
    p.moved(r, grip + Vec2::Y * 0.5, 0.2);
    steps(&mut p, 10);
    assert_eq!(p.brain.act, Hold);
    let hit = p.brain.hold.unwrap();
    let held = |p: &Pet| {
        p.drawing
            .screen_point(hit.position(r, &p.drawing.points).truncate())
    };
    let frame = p.frame;
    for i in 1..=5 {
        let q = grip + Vec2::new(0.04 * i as f32, 0.5);
        p.moved(r, q, 0.75 + i as f32 * 0.005);
        p.stick();
        assert!(held(&p).distance(q) < 1e-3, "{:?} {q:?}", held(&p));
    }
    assert_eq!(p.frame, frame);
    assert_eq!(p.stick().length(), 0., "nothing left to catch up");
}

#[test]
fn the_held_drawing_stays_inside_the_screen_between_poses() {
    let r = rig();
    let mut p = pet();
    let from = grab_tie(&mut p) + Vec2::Y * 0.6;
    p.moved(r, from, 0.2);
    steps(&mut p, 10);
    let edge = Vec2::new(p.brain.limits.x - 0.01, from.y);
    for i in 1..=48 {
        let t = 0.7 + i as f32 / 120.;
        p.moved(r, from.lerp(edge, (i as f32 / 42.).min(1.)), t);
        p.advance(r, 1. / 120., t);
        p.stick();
        check(&p);
    }
}

#[test]
fn a_flick_shows_the_last_touch_even_when_it_arrives_on_release() {
    use winit::event::TouchPhase::*;
    let r = rig();
    let view = View::new(1024, 704, 1.);
    let mut input = touch::TouchInput::default();
    let mut p = pet();
    let start = visible(&p, rig::TIE);
    let grip = start + Vec2::Y * 0.7;
    let end = grip + Vec2::new(0.16, 0.05);
    let mut send =
        |p: &mut Pet, phase, q, t| input.event(finger(&view, 1, phase, q), t, &view, 1., r, p);
    send(&mut p, Started, start, 0.);
    send(&mut p, Moved, grip, 0.2);
    steps(&mut p, 10);
    let hit = p.brain.hold.unwrap();
    let frame = p.frame;
    send(&mut p, Ended, end, 0.71);
    assert_eq!(p.brain.act, Drop);
    p.advance(r, 1. / 120., 0.71);
    let slide = p.stick();
    let held = p
        .drawing
        .screen_point(hit.position(r, &p.drawing.points).truncate());
    assert_eq!(p.frame, frame);
    assert!(held.distance(end) < 1e-4, "{held} {end}");
    assert!(slide.distance(end - grip) < 1e-4);
    assert_eq!(p.stick(), Vec2::ZERO);
}

#[test]
fn a_click_releases_the_latest_hanging_position_once() {
    let r = rig();
    let mut p = pet();
    let start = Vec2::new(0., 1.43);
    p.moved(r, start, 0.);
    p.brain.enter(Hang);
    steps(&mut p, 6);
    assert_eq!(p.stick(), Vec2::ZERO, "the pose already includes the grip");
    let by = Vec2::new(0.08, 0.06);
    p.moved(r, start + by * 0.5, 0.31);
    p.moved(r, start + by, 0.32);
    p.button(r, true, 0.32);
    assert_eq!(p.brain.act, Drop);
    assert!(p.stick().distance(by) < 1e-4);
    assert_eq!(p.stick(), Vec2::ZERO);
}

#[test]
fn called_from_the_next_screen_she_runs_all_the_way_to_the_edge() {
    let r = rig();
    // On a wide screen the run takes longer than a chase usually lasts.
    let mut p = Pet::new(r, 5, View::new(2600, 704, 1.).limits());
    p.brain.x = -p.brain.edge();
    p.brain
        .pointer_event(Vec2::new(-p.brain.limits.x + 1., 1.2), Vec2::ZERO);
    p.brain.respond(Intent::Call);
    let next = Vec2::new(p.brain.limits.x + 2., 1.2);
    p.brain.open = [0., 3.];
    let mut n = 0;
    while p.brain.x < p.brain.limits.x {
        p.brain.pointer_event(next, Vec2::ZERO);
        p.brain.run_on(2.);
        p.step(r);
        n += 1;
        assert!(p.brain.chase_active, "gave up after {n}");
        assert!(n < 1200, "never got there");
    }
    assert!(n as f32 * DT > 11., "too short to prove anything: {n}");
    // Without a screen there, the edge is still a wall.
    let mut p = pet();
    p.brain
        .pointer_event(Vec2::new(p.brain.limits.x - 0.2, 1.2), Vec2::ZERO);
    p.brain.respond(Intent::Call);
    p.brain.run_on(5.);
    let next = Vec2::new(p.brain.limits.x + 2., 1.2);
    for _ in 0..200 {
        p.brain.pointer_event(next, Vec2::ZERO);
        p.step(r);
        check(&p);
    }
    assert!(!p.brain.chase_active, "bumped into the edge");
}

#[test]
fn called_from_the_next_screen_she_goes_on_after_running_off_a_window() {
    let r = rig();
    for away in [true, false] {
        let mut p = pet();
        let edge = p.brain.edge();
        p.brain.set_ledges(vec![ledge(7, -1.3, 1.1, 0.74)], 1.);
        let grip = grab_tie(&mut p);
        p.moved(r, grip + Vec2::Y * 1.34, 0.2);
        steps(&mut p, 14);
        p.button(r, false, 0.92);
        steps(&mut p, 60);
        assert!(p.brain.seat().is_some());
        let goal = Vec2::new(p.brain.limits.x + if away { 2. } else { -0.2 }, 1.2);
        p.brain.pointer_event(goal, Vec2::ZERO);
        p.brain.respond(Intent::Call);
        let (mut fell, mut there) = (false, false);
        for _ in 0..600 {
            p.brain.pointer_event(goal, Vec2::ZERO);
            if away {
                p.brain.run_on(2.);
                p.brain.open = [0., 3.];
            }
            p.step(r);
            fell |= p.brain.act == Drop;
            there |= fell && p.brain.x > p.brain.limits.x;
        }
        assert!(fell, "the window ends at 1.1 of {edge}");
        // Ordinary calls still end with the fall.
        assert_eq!(there, away);
    }
}

#[test]
fn on_a_window_that_reaches_the_edge_she_gets_there_without_a_bump() {
    let r = rig();
    let mut p = pet();
    let right = p.brain.limits.x + 1.;
    p.brain.set_ledges(vec![ledge(7, -1.3, right, 0.74)], 1.);
    let grip = grab_tie(&mut p);
    p.moved(r, grip + Vec2::Y * 1.34, 0.2);
    steps(&mut p, 14);
    p.button(r, false, 0.92);
    steps(&mut p, 60);
    let goal = Vec2::new(right + 1., 1.2);
    p.brain.pointer_event(goal, Vec2::ZERO);
    p.brain.respond(Intent::Call);
    let mut n = 0;
    p.brain.open = [0., 3.];
    while p.brain.x < p.brain.limits.x - 0.05 {
        p.brain.pointer_event(goal, Vec2::ZERO);
        p.brain.run_on(2.);
        p.step(r);
        n += 1;
        assert!(p.brain.act != Bump && n < 600, "stuck in {:?}", p.brain.act);
    }
    // The next screen does not have this window.
    p.brain.set_ledges(vec![], 1.);
    assert_eq!(p.brain.act, Drop);
    for _ in 0..80 {
        p.brain.pointer_event(Vec2::new(0., 1.2), Vec2::ZERO);
        p.step(r);
    }
    assert!(p.brain.chase_active, "forgot the call in {:?}", p.brain.act);
}

#[test]
fn where_the_desktop_goes_on_the_hand_carries_her_across_the_edge_in_one_piece() {
    let r = rig();
    for open in [false, true] {
        let mut p = pet();
        let edge = p.brain.limits.x;
        p.brain.open = [0., if open { 3. } else { 0. }];
        let grip = grab_tie(&mut p);
        p.moved(r, Vec2::new(edge, grip.y + 0.7), 0.4);
        steps(&mut p, 12);
        let (lo, hi) = p.drawing.bounds();
        assert_eq!(hi.x > edge + 0.2, open, "{hi}");
        if !open {
            continue;
        }
        assert!(lo.x < edge - 0.2, "both monitors show a part of her");
        // The next monitor takes over. Only the origin of her world changes.
        let by = Vec2::new(-2. * edge, 0.);
        let before = (p.drawing.bounds(), p.brain.pointer.unwrap());
        p.relocate(by);
        p.brain.open = [3., 0.];
        steps(&mut p, 1);
        let after = p.drawing.bounds();
        assert!((after.0 - by).distance(before.0.0) < 0.12);
        assert!((after.1 - by).distance(before.0.1) < 0.12);
        assert_eq!(p.brain.pointer, Some(before.1 + by));
        // Let go there, she lands across the seam and is not pushed off it.
        p.button(r, false, 2.);
        steps(&mut p, 40);
        assert!(p.drawing.bounds().0.x < -edge);
    }
}

#[test]
fn a_spin_turns_the_displayed_pose_between_drawings() {
    let r = rig();
    let heading = |d: &render::Drawing| {
        let point = |id: usize| d.screen_point(d.points[r.parts[id].vertices.start].truncate());
        (point(rig::CAP) - (point(rig::BOOTS[0]) + point(rig::BOOTS[1])) * 0.5).to_angle()
    };
    for (mode, rate, direction) in [(Hold, 120, 1.), (Hang, 60, -1.)] {
        let mut p = pet();
        let center = Vec2::new(0., 2.17);
        let start = center + Vec2::X * 0.46;
        if mode == Hold {
            grab_tie(&mut p);
            p.moved(r, start, 0.1);
        } else {
            p.moved(r, start, 0.);
            p.brain.enter(Hang);
        }
        steps(&mut p, 23);
        let mut previous = heading(&p.drawing);
        let mut peak = 0f32;
        let mut turns = 0;
        let initial = p.frame;
        for i in 1..=rate {
            let t = i as f32 / rate as f32;
            let q = center + Vec2::from_angle(direction * std::f32::consts::TAU * 2.15 * t) * 0.46;
            p.moved(r, q, t + 1.21);
            p.advance(r, 1. / rate as f32, t + 1.21);
            p.stick();
            assert_eq!(p.brain.act, mode);
            let d = &p.drawing;
            let pin = match mode {
                Hold => p.brain.hold.unwrap().position(r, &d.points).truncate(),
                _ => d.pin.unwrap(),
            };
            assert!(d.screen_point(pin).distance(q) < 1e-4);
            let angle = heading(d);
            if i > rate / 2 {
                let change = brain::wrap(angle - previous).abs().to_degrees();
                peak = peak.max(change);
                turns += i32::from(change > 0.08);
            }
            previous = angle;
        }
        assert_eq!(p.frame - initial, crate::timing::FPS as u64);
        assert_eq!(turns, rate / 2, "{mode:?} at {rate} Hz, peak jump {peak}°");
        assert!(peak < 1200. / rate as f32, "{mode:?}: {peak}°");
    }
}

#[test]
fn redraws_accumulate_subpixel_motion_and_keep_fast_drags_responsive() {
    let mut p = pet();
    let scale = 160.;
    let last = p.drawing.placement();
    let (lo, hi) = p.drawing.pose_bounds();
    let center = (lo + hi) * 0.5;
    p.drawing.turn(0.00001, center);
    assert!(!p.drawing.moved_since(last, scale), "imperceptible wobble");
    p.drawing.turn(0.01, center);
    assert!(p.drawing.moved_since(last, scale), "spin in place");
    p.drawing.turn(0., center);
    for step in 1..=3 {
        p.ride(Vec2::X * 0.1 / scale);
        assert_eq!(p.drawing.moved_since(last, scale), step == 3);
    }

    let r = rig();
    let from = grab_tie(&mut p) + Vec2::Y * 0.7;
    p.moved(r, from, 0.2);
    steps(&mut p, 10);
    let mut shown = p.drawing.placement();
    let mut redraws = 0;
    let initial_frame = p.frame;
    for i in 1..=120 {
        let t = i as f32 / 120.;
        let q = from + Vec2::X * (t * 1.5 - 0.75);
        p.moved(r, q, 0.7 + t);
        let previous = p.frame;
        p.advance(r, 1. / 120., 0.7 + t);
        p.stick();
        if previous != p.frame || p.drawing.moved_since(shown, scale) {
            shown = p.drawing.placement();
            redraws += 1;
        }
    }
    assert_eq!(p.frame - initial_frame, 20);
    assert_eq!(redraws, 120);
}
