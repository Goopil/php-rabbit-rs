//! Opt-in experiment restricted to the identified isolated `RabbitMQ` audit lab.

use std::time::{Duration, SystemTime, UNIX_EPOCH};

use rabbit_rs_core::{
    config::{BrokerConfig, Credentials, Endpoint, TlsConfig},
    transport::{Headers, QueueKind, QueueSpec, Transport, lapin::LapinTransport},
};

#[tokio::test]
#[ignore = "requires the verified isolated RabbitMQ audit lab"]
async fn passive_redeclare_renews_quorum_queue_expiry() {
    assert_eq!(
        std::env::var("PAYLOAD_AUDIT_CONTAINER").as_deref(),
        Ok("rabbitrs-audit-7f3e-rabbitmq-1-1")
    );
    let lab_helper = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../../packages/laravel-queue/tests/Experiments/AuditLab.php");
    let identity = std::process::Command::new("php")
        .args(["-r", "require $argv[1]; payloadAuditBrokerIdentity();"])
        .arg(lab_helper)
        .output()
        .expect("verify the isolated lab identity");
    assert!(
        identity.status.success(),
        "lab identity verification failed"
    );
    let broker = BrokerConfig {
        name: "lab".into(),
        hosts: vec![Endpoint::new("localhost", 5672)],
        vhost: "/orders-eu".into(),
        credentials: Credentials::new("admin", "admin_lab"),
        tls: TlsConfig::disabled(),
        heartbeat: Duration::from_secs(30),
    };
    let connection = LapinTransport
        .connect(&broker)
        .await
        .expect("lab connection");
    let suffix = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    let spec = |label, kind| QueueSpec {
        name: format!("rabbit-rs-it-expiry-{suffix}-{label}"),
        durable: true,
        exclusive: false,
        auto_delete: false,
        kind,
        dead_letter_exchange: None,
        dead_letter_routing_key: None,
        message_ttl: None,
        expires: Some(Duration::from_secs(4)),
        delivery_limit: None,
        arguments: Headers::new(),
    };
    let queues = [
        (spec("quorum-passive", QueueKind::Quorum), false),
        (spec("quorum-active", QueueKind::Quorum), true),
        (spec("classic-active", QueueKind::Classic), true),
    ];
    let channel = connection.open_publisher().await.unwrap();
    for (queue, _) in &queues {
        channel.declare_queue(queue).await.unwrap();
    }
    channel.close().await.unwrap();
    let started = tokio::time::Instant::now();
    let mut alive = [true; 3];
    while started.elapsed() < Duration::from_secs(12) {
        tokio::time::sleep(Duration::from_secs(1)).await;
        for (index, (queue, renew)) in queues.iter().enumerate() {
            if !alive[index] {
                continue;
            }
            let channel = connection.open_publisher().await.unwrap();
            if channel.verify_queue(queue).await.is_err() {
                alive[index] = false;
                eprintln!("{} disappeared after {:?}", queue.name, started.elapsed());
            } else if *renew {
                channel.declare_queue(queue).await.expect("renew queue");
            }
            let _ = channel.close().await;
        }
    }
    eprintln!("surviving queues: {alive:?}");
    assert!(alive[2], "classic active control did not survive");
    assert!(
        alive[1],
        "active redeclares did not renew the quorum queue lease"
    );
    assert!(
        alive[0],
        "passive redeclares did not renew the quorum queue lease"
    );
}
