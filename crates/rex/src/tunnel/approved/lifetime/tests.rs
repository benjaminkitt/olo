use super::*;

#[test]
fn a_fixed_deadline_survives_connections_and_a_restart() {
    let now = Instant::now();
    let wall = SystemTime::now();
    let elapsed = |s| Duration::from_secs(s);
    let timer = Timer::start(Lifetime::After(900), now);
    let due = Some(now + elapsed(900));
    assert_eq!(timer.deadline(true, now + elapsed(200)), due);
    assert_eq!(timer.deadline(false, now + elapsed(400)), due);
    let saved = timer.save(now + elapsed(450), wall);
    let restored = saved.restore(now + elapsed(460), wall + elapsed(10)).unwrap();
    assert_eq!(restored.deadline(true, now + elapsed(500)), due);
    assert!(restored.elapsed(now + elapsed(900)));
    assert!(saved.restore(now + elapsed(901), wall + elapsed(451)).is_err());
    assert!(saved.restore(now, wall - elapsed(1)).is_err());
}

#[test]
fn idle_starts_after_the_last_connection_and_retries_do_not_reset_it() {
    let now = Instant::now();
    let at = |s| now + Duration::from_secs(s);
    let timer = Timer::start(Lifetime::Idle(600), now);
    assert_eq!(timer.deadline(false, now), Some(at(600)));
    assert_eq!(timer.deadline(false, at(200)), Some(at(600)));
    assert_eq!(timer.deadline(true, at(250)), None);
    assert_eq!(timer.deadline(true, at(900)), None);
    assert!(!timer.elapsed(at(1400)));
    assert_eq!(timer.deadline(false, at(1500)), Some(at(2100)));
    assert_eq!(timer.deadline(false, at(1800)), Some(at(2100)));
    assert_eq!(timer.deadline(true, at(2000)), None);
    assert_eq!(timer.deadline(false, at(2200)), Some(at(2800)));
    assert!(timer.elapsed(at(2800)));
}

#[test]
fn an_upgrade_charges_the_idle_time_spent_switching_process_images() {
    let now = Instant::now();
    let wall = SystemTime::now();
    let timer = Timer::start(Lifetime::Idle(600), now);
    timer.deadline(true, now);
    let handoff = serde_json::to_vec(&timer.save(now, wall)).unwrap();
    let mut saved: Saved = serde_json::from_slice(&handoff).unwrap();
    let gap = Duration::from_secs(10);
    let restored = saved.restore(now + gap, wall + gap).unwrap();
    assert_eq!(restored.deadline(false, now + gap), Some(now + Duration::from_secs(600)));
    saved.remaining = Duration::from_secs(601);
    assert!(saved.restore(now, wall).is_err());
    assert!(saved.restore(now + gap, wall + gap).is_err());
}

#[test]
fn only_a_confirmed_time_moves_an_ordinary_port_to_the_expiring_relay() {
    let request = super::super::Request::read(false, "0", "8080").unwrap();
    assert_eq!(request.ordinary(), Some((0, 8080)));
    assert!(request.clone().with_lifetime(Lifetime::After(0)).is_err());
    let limited = request.with_lifetime(Lifetime::Idle(600)).unwrap();
    assert_eq!(limited.lifetime(), Some(Lifetime::Idle(600)));
    assert!(limited.ordinary().is_none());
}
