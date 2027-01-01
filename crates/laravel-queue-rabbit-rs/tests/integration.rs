//! Real-broker integration tests, run by `scripts/test-integration.sh`
//! against the `RabbitMQ` lab (compiled behind the `integration` feature).
//!
//! Conventions: queues are prefixed `rabbit-rs-it-laravel-` (the lab's
//! `rabbit_rs` user may declare that pattern), and each run suffixes names
//! with its process id so reruns never collide.

#![cfg(feature = "integration")]

use std::time::Duration;

use laravel::queue::{Driver as _, Reservation, ReservedJob as _};
use laravel_queue_rabbit_rs::{RabbitMqSettings, RabbitRsDriver, TlsSettings};
use rabbit_rs_core::config::TopologyMode;
use rabbit_rs_core::transport::QueueKind;

mod lab {
    use super::*;

    /// Lab settings on the orders vhost; Declare mode so the driver owns its
    /// topology and no external declaration is needed.
    pub fn settings(queue: &str) -> RabbitMqSettings {
        RabbitMqSettings {
            hosts: vec![("localhost".to_owned(), 5672)],
            vhost: "/orders-eu".to_owned(),
            username: "rabbit_rs".to_owned(),
            password: "rabbit_rs_lab".to_owned(),
            queue: queue.to_owned(),
            exchange: None,
            routing_key: None,
            prefetch: 10,
            confirm_timeout: Duration::from_secs(10),
            topology: TopologyMode::Declare,
            queue_kind: QueueKind::Quorum,
            tls: None::<TlsSettings>,
        }
    }

    pub fn unique_queue(label: &str) -> String {
        format!("rabbit-rs-it-laravel-{label}-{}", std::process::id())
    }

    /// Drops leftover state from a previous run; a missing queue is fine.
    pub async fn clear_or_ignore(driver: &RabbitRsDriver, queue: &str) {
        let _ = driver.clear(queue).await;
    }

    /// Restarts the lab's `RabbitMQ` node 1 (kills every connection to it).
    pub fn restart_broker() {
        let container = rabbitmq_container();
        let restarted = std::process::Command::new("docker")
            .args(["restart", &container])
            .output()
            .expect("docker restart must run in the lab environment");
        assert!(
            restarted.status.success(),
            "docker restart failed: {}",
            String::from_utf8_lossy(&restarted.stderr)
        );
        restore_configure_permission();
    }

    /// Restores the `rabbit_rs` configure permission the lab re-import
    /// narrows on every node boot. Blocks until the node accepts commands,
    /// which also waits out the boot.
    fn restore_configure_permission() {
        let deadline = std::time::Instant::now() + Duration::from_secs(90);
        loop {
            let output = std::process::Command::new("docker")
                .args([
                    "exec",
                    &rabbitmq_container(),
                    "rabbitmqctl",
                    "set_permissions",
                    "-p",
                    "/orders-eu",
                    "rabbit_rs",
                    "^(amq\\.|rabbit-rs-it-|rabbit-rs\\.)",
                    ".*",
                    ".*",
                ])
                .output()
                .expect("docker exec must run in the lab environment");
            if output.status.success() {
                return;
            }
            assert!(
                std::time::Instant::now() < deadline,
                "the lab never restored the rabbit-rs configure permission after the node restart: {}",
                String::from_utf8_lossy(&output.stderr)
            );
            std::thread::sleep(Duration::from_secs(1));
        }
    }

    /// Finds the lab container backing `localhost:5672`: the one container
    /// owned by this repository's Compose project and service, with the
    /// expected host-port binding. Refuses to restart a container unless its
    /// Compose identity is verified.
    fn rabbitmq_container() -> String {
        let compose_file = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../../lab/rabbitmq/compose.yaml")
            .canonicalize()
            .expect("RabbitMQ lab Compose file must exist");
        let compose_file = compose_file
            .to_str()
            .expect("RabbitMQ lab Compose path must be UTF-8");
        let output = std::process::Command::new("docker")
            .args([
                "compose",
                "--project-name",
                "rabbitrs",
                "--file",
                compose_file,
                "--profile",
                "with-plugin",
                "--profile",
                "without-plugin",
                "--profile",
                "with-tls",
                "ps",
                "--quiet",
            ])
            .output()
            .expect("docker Compose must be available for the lab integration tests");
        assert!(
            output.status.success(),
            "docker Compose could not inspect the rabbitrs lab: {}",
            String::from_utf8_lossy(&output.stderr)
        );

        let ids = String::from_utf8_lossy(&output.stdout);
        let mut candidates = Vec::new();
        for id in ids.lines().filter(|id| !id.is_empty()) {
            let inspection = std::process::Command::new("docker")
                .args([
                    "inspect",
                    "--format",
                    r#"{{.Id}}|{{index .Config.Labels "com.docker.compose.project"}}|{{index .Config.Labels "com.docker.compose.service"}}|{{json .NetworkSettings.Ports}}"#,
                    id,
                ])
                .output()
                .expect("docker inspect must run for the Compose-owned container");
            assert!(
                inspection.status.success(),
                "docker inspect failed for Compose container {id}: {}",
                String::from_utf8_lossy(&inspection.stderr)
            );
            let details = String::from_utf8_lossy(&inspection.stdout);
            let mut fields = details.trim().splitn(4, '|');
            let (Some(container_id), Some(project), Some(service), Some(ports)) =
                (fields.next(), fields.next(), fields.next(), fields.next())
            else {
                panic!("docker inspect returned an invalid identity for container {id}");
            };
            if container_id == id && is_lab_node(project, service, ports) {
                candidates.push(container_id.to_owned());
            }
        }

        match candidates.as_slice() {
            [container] => container.clone(),
            [] => panic!(
                "no rabbitrs Compose service binds host port 5672; start the lab with scripts/lab-up.sh"
            ),
            _ => panic!(
                "multiple rabbitrs Compose services bind host port 5672: {candidates:?}; refusing to restart"
            ),
        }
    }

    fn is_lab_node(project: &str, service: &str, ports: &str) -> bool {
        project == "rabbitrs"
            && matches!(service, "rabbitmq-1" | "rabbitmq-1-np")
            && ports.contains("\"HostPort\":\"5672\"")
    }

    #[test]
    fn container_guard_requires_the_expected_compose_identity() {
        let ports = r#"{"5672/tcp":[{"HostIp":"0.0.0.0","HostPort":"5672"}]}"#;

        assert!(is_lab_node("rabbitrs", "rabbitmq-1", ports));
        assert!(is_lab_node("rabbitrs", "rabbitmq-1-np", ports));
        assert!(!is_lab_node("foreign-project", "rabbitmq-1", ports));
        assert!(!is_lab_node("rabbitrs", "unrelated-service", ports));
        assert!(!is_lab_node(
            "rabbitrs",
            "rabbitmq-1",
            r#"{"5672/tcp":[{"HostPort":"5673"}]}"#
        ));
    }
}

#[tokio::test]
async fn push_reserve_delete_happy_path() {
    let queue = lab::unique_queue("happy");
    let driver =
        RabbitRsDriver::connect(lab::settings(&queue).compile().expect("settings compile"))
            .expect("the driver settings require Safe mode without a core attempt cap");
    lab::clear_or_ignore(&driver, &queue).await;

    driver
        .push(
            &queue,
            r#"{"job":"App\\Jobs\\Ship","data":{"id":7}}"#.to_owned(),
            Duration::ZERO,
        )
        .await
        .expect("push confirmed");

    let job = tokio::time::timeout(
        Duration::from_secs(15),
        driver.reserve(std::slice::from_ref(&queue)),
    )
    .await
    .expect("reserve within timeout")
    .expect("reserve succeeds")
    .expect("a job is available");
    assert_eq!(job.queue(), queue);
    assert_eq!(
        job.payload(),
        r#"{"job":"App\\Jobs\\Ship","data":{"id":7}}"#
    );
    assert_eq!(job.attempts(), 1);

    assert_eq!(job.delete().await.expect("delete"), Reservation::Held);
}

#[tokio::test]
async fn release_redelivers_to_second_reserve() {
    let queue = lab::unique_queue("release");
    let driver =
        RabbitRsDriver::connect(lab::settings(&queue).compile().expect("settings compile"))
            .expect("the driver settings require Safe mode without a core attempt cap");
    lab::clear_or_ignore(&driver, &queue).await;

    driver
        .push(&queue, r#"{"n":1}"#.to_owned(), Duration::ZERO)
        .await
        .expect("push");

    let job = tokio::time::timeout(
        Duration::from_secs(15),
        driver.reserve(std::slice::from_ref(&queue)),
    )
    .await
    .expect("first reserve")
    .expect("job")
    .expect("job");
    assert_eq!(
        job.release(Duration::ZERO).await.expect("release"),
        Reservation::Held
    );

    let redelivered = tokio::time::timeout(
        Duration::from_secs(15),
        driver.reserve(std::slice::from_ref(&queue)),
    )
    .await
    .expect("second reserve")
    .expect("reserve succeeds")
    .expect("redelivered job");
    assert_eq!(redelivered.payload(), r#"{"n":1}"#);
    assert_eq!(
        redelivered.attempts(),
        2,
        "a redelivery counts as another attempt"
    );
    assert_eq!(
        redelivered.delete().await.expect("delete"),
        Reservation::Held
    );
}

#[tokio::test]
async fn delayed_job_arrives_after_expiry() {
    let queue = lab::unique_queue("delay");
    let driver =
        RabbitRsDriver::connect(lab::settings(&queue).compile().expect("settings compile"))
            .expect("the driver settings require Safe mode without a core attempt cap");
    lab::clear_or_ignore(&driver, &queue).await;

    let started = std::time::Instant::now();
    driver
        .push(&queue, r#"{"n":1}"#.to_owned(), Duration::from_millis(500))
        .await
        .expect("delayed push");

    let job = tokio::time::timeout(
        Duration::from_secs(30),
        driver.reserve(std::slice::from_ref(&queue)),
    )
    .await
    .expect("delayed job arrives")
    .expect("reserve succeeds")
    .expect("job");
    let elapsed = started.elapsed();
    assert!(
        elapsed >= Duration::from_millis(500),
        "a delayed job must not arrive before its delay: {elapsed:?}"
    );
    assert!(
        elapsed < Duration::from_secs(15),
        "a 500ms delay must ride the 1s bucket, not the largest one: {elapsed:?}"
    );
    assert_eq!(job.delete().await.expect("delete"), Reservation::Held);
}

#[tokio::test]
async fn release_with_delay_redelivers_after_bucket_expiry() {
    let queue = lab::unique_queue("release-delay");
    let driver =
        RabbitRsDriver::connect(lab::settings(&queue).compile().expect("settings compile"))
            .expect("the driver settings require Safe mode without a core attempt cap");
    lab::clear_or_ignore(&driver, &queue).await;

    driver
        .push(&queue, r#"{"n":1}"#.to_owned(), Duration::ZERO)
        .await
        .expect("push");

    let job = tokio::time::timeout(
        Duration::from_secs(15),
        driver.reserve(std::slice::from_ref(&queue)),
    )
    .await
    .expect("first reserve")
    .expect("reserve succeeds")
    .expect("job");
    // 500ms rides the 1s bucket: the delayed republish is confirmed, the
    // original is acked, and the job comes back after the bucket expires.
    assert_eq!(
        job.release(Duration::from_millis(500))
            .await
            .expect("delayed release"),
        Reservation::Held
    );

    let redelivered = tokio::time::timeout(
        Duration::from_secs(30),
        driver.reserve(std::slice::from_ref(&queue)),
    )
    .await
    .expect("delayed redelivery")
    .expect("reserve succeeds")
    .expect("redelivered job");
    assert_eq!(redelivered.payload(), r#"{"n":1}"#);
    assert_eq!(
        redelivered.attempts(),
        2,
        "a delayed release rewrites attempts"
    );
    assert_eq!(
        redelivered.delete().await.expect("delete"),
        Reservation::Held
    );
}

#[tokio::test]
async fn clear_empties_queue() {
    let queue = lab::unique_queue("clear");
    let driver =
        RabbitRsDriver::connect(lab::settings(&queue).compile().expect("settings compile"))
            .expect("the driver settings require Safe mode without a core attempt cap");
    lab::clear_or_ignore(&driver, &queue).await;

    for n in 0..3 {
        driver
            .push(&queue, format!(r#"{{"n":{n}}}"#), Duration::ZERO)
            .await
            .expect("push");
    }

    assert_eq!(driver.clear(&queue).await.expect("clear"), 3);
    let sizes = driver
        .sizes(&queue)
        .await
        .expect("sizes read")
        .expect("driver reports sizes");
    assert_eq!(sizes.pending, 0, "the queue must be empty after clear");
}

#[tokio::test]
async fn two_workers_reserve_without_duplicate_within_lease() {
    let queue = lab::unique_queue("two-workers");
    let driver_a =
        RabbitRsDriver::connect(lab::settings(&queue).compile().expect("settings compile"))
            .expect("the driver settings require Safe mode without a core attempt cap");
    let driver_b =
        RabbitRsDriver::connect(lab::settings(&queue).compile().expect("settings compile"))
            .expect("the driver settings require Safe mode without a core attempt cap");
    lab::clear_or_ignore(&driver_a, &queue).await;

    for n in 0..4 {
        driver_a
            .push(&queue, format!(r#"{{"n":{n}}}"#), Duration::ZERO)
            .await
            .expect("push");
    }

    let worker = |driver: RabbitRsDriver, queue: String| async move {
        let mut handled = Vec::new();
        loop {
            // A quiet 15s window means this worker got no further delivery;
            // the union assertion below still pins exactly-once handling.
            let reserved = tokio::time::timeout(
                Duration::from_secs(15),
                driver.reserve(std::slice::from_ref(&queue)),
            )
            .await;
            let Ok(Ok(Some(job))) = reserved else { break };
            handled.push(job.payload().to_owned());
            assert_eq!(job.delete().await.expect("delete"), Reservation::Held);
        }
        handled
    };
    let (handled_a, handled_b) = tokio::join!(
        worker(driver_a, queue.clone()),
        worker(driver_b, queue.clone())
    );

    let mut all: Vec<String> = handled_a.into_iter().chain(handled_b).collect();
    let count = all.len();
    all.sort();
    all.dedup();
    assert_eq!(
        all.len(),
        4,
        "every job must be reserved exactly once: {all:?}"
    );
    assert_eq!(count, 4, "no duplicate deliveries: {all:?}");
}

#[tokio::test]
async fn ack_survives_reconnect_only_when_generation_current() {
    let queue = lab::unique_queue("reconnect");
    let driver =
        RabbitRsDriver::connect(lab::settings(&queue).compile().expect("settings compile"))
            .expect("the driver settings require Safe mode without a core attempt cap");
    lab::clear_or_ignore(&driver, &queue).await;

    driver
        .push(&queue, r#"{"n":1}"#.to_owned(), Duration::ZERO)
        .await
        .expect("push");
    let job = tokio::time::timeout(
        Duration::from_secs(15),
        driver.reserve(std::slice::from_ref(&queue)),
    )
    .await
    .expect("reserve")
    .expect("reserve succeeds")
    .expect("job");

    // Kill every connection to node 1 while the job is reserved.
    lab::restart_broker();

    // The old generation is stale: renew must report Lost, and settling the
    // stale token must report Lost too — never a false Held.
    let mut stale_reported = false;
    let deadline = std::time::Instant::now() + Duration::from_secs(120);
    while std::time::Instant::now() < deadline {
        if matches!(job.renew().await, Ok(Reservation::Lost)) {
            stale_reported = true;
            break;
        }
        tokio::time::sleep(Duration::from_millis(200)).await;
    }
    assert!(
        stale_reported,
        "renew must report Lost after the connection dies"
    );
    assert_eq!(
        job.delete().await.expect("stale settle resolves"),
        Reservation::Lost,
        "a stale token must not ack"
    );

    // The stale job was never acked, so at-least-once redelivers it; the
    // fresh push must arrive too. Both settle Held on the new generation.
    driver
        .push(&queue, r#"{"n":2}"#.to_owned(), Duration::ZERO)
        .await
        .expect("push after recovery");
    let mut seen: Vec<String> = Vec::new();
    let deadline = std::time::Instant::now() + Duration::from_secs(60);
    while !seen.iter().any(|payload| payload == r#"{"n":2}"#) {
        assert!(
            std::time::Instant::now() < deadline,
            "never received the post-recovery job; saw {seen:?}"
        );
        let job = tokio::time::timeout(
            Duration::from_secs(30),
            driver.reserve(std::slice::from_ref(&queue)),
        )
        .await
        .expect("reserve after recovery")
        .expect("reserve succeeds")
        .expect("job");
        seen.push(job.payload().to_owned());
        assert_eq!(job.delete().await.expect("delete"), Reservation::Held);
    }
    assert!(
        seen.iter().any(|payload| payload == r#"{"n":1}"#),
        "the stale job must be redelivered — its Lost settlement never reached the broker: {seen:?}"
    );
}
