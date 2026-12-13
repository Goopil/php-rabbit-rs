//! Attempt-count behavior across broker redelivery and application retries.

use std::num::NonZeroU32;

use rabbit_rs_core::{
    consumer::{APPLICATION_ATTEMPTS_HEADER, AttemptsErrorKind, AttemptsResolver, Headers},
    transport::HeaderValue,
};

fn headers(values: &[(&str, i64)]) -> Headers {
    values
        .iter()
        .map(|(name, value)| ((*name).to_owned(), HeaderValue::Integer(*value)))
        .collect()
}

#[test]
fn classic_four_immediate_redeliveries_remain_indistinguishable() {
    let resolver = AttemptsResolver::default().with_max_attempts(NonZeroU32::new(3));
    let empty = Headers::new();
    assert_eq!(resolver.resolve(&empty, false).unwrap(), 1);

    let attempts: Vec<_> = (0..4)
        .map(|_| resolver.resolve(&empty, true).unwrap())
        .collect();
    assert_eq!(attempts, [2, 2, 2, 2]);
}

#[test]
fn classic_immediate_redeliveries_do_not_advance_an_application_attempt() {
    let resolver = AttemptsResolver::default();
    let prior_delayed_release = headers(&[(APPLICATION_ATTEMPTS_HEADER, 5)]);
    for _ in 0..4 {
        assert_eq!(resolver.resolve(&prior_delayed_release, true).unwrap(), 5);
    }
}

#[test]
fn quorum_redeliveries_without_an_application_header_reach_the_limit() {
    let resolver = AttemptsResolver::default().with_max_attempts(NonZeroU32::new(3));
    for failed_deliveries in 0..3 {
        let result = resolver.resolve(
            &headers(&[("x-delivery-count", failed_deliveries)]),
            failed_deliveries > 0,
        );
        assert_eq!(
            result.unwrap(),
            u32::try_from(failed_deliveries).unwrap() + 1
        );
    }

    let error = resolver
        .resolve(&headers(&[("x-delivery-count", 3)]), true)
        .unwrap_err();
    assert_eq!(error.kind(), AttemptsErrorKind::MaxAttempts);
    assert_eq!(error.attempts(), 4);
    assert_eq!(error.max_attempts(), Some(3));
}

#[test]
fn a_delayed_republication_preserves_its_application_attempt_on_first_delivery() {
    let resolver = AttemptsResolver::default();
    let headers = headers(&[(APPLICATION_ATTEMPTS_HEADER, 5), ("x-delivery-count", 0)]);
    assert_eq!(resolver.resolve(&headers, false).unwrap(), 5);
}

#[test]
fn a_quorum_redelivery_can_be_masked_by_an_application_attempt() {
    let resolver = AttemptsResolver::default().with_max_attempts(NonZeroU32::new(5));
    let delivery = headers(&[(APPLICATION_ATTEMPTS_HEADER, 5), ("x-delivery-count", 1)]);
    assert_eq!(resolver.resolve(&delivery, true).unwrap(), 5);
}

#[test]
fn an_acquired_count_can_also_be_masked_by_an_application_attempt() {
    let resolver = AttemptsResolver::default();
    let delivery = headers(&[(APPLICATION_ATTEMPTS_HEADER, 5), ("x-acquired-count", 2)]);
    assert_eq!(resolver.resolve(&delivery, true).unwrap(), 5);
}

// Acceptance candidate only: before changing production resolution, establish
// whether the broker's count starts at zero after each supported delayed route.
// Some RabbitMQ versions retain delivery-count headers across dead lettering.
#[test]
#[ignore = "requires broker evidence for counter provenance after delayed routing"]
fn a_quorum_redelivery_after_a_delayed_republication_advances_the_application_attempt() {
    let resolver = AttemptsResolver::default();
    let headers = headers(&[(APPLICATION_ATTEMPTS_HEADER, 5), ("x-delivery-count", 1)]);
    assert_eq!(resolver.resolve(&headers, true).unwrap(), 6);
}
