//! Framework service provider: registers the `rabbitmq` queue driver.

use laravel::container::{Container, Registrar};
use laravel::foundation::ServiceProvider;
use laravel::queue::ConnectionDefinition;

use crate::RabbitRsDriver;
use crate::settings::RabbitMqSettings;

/// Registers the `rabbitmq` queue driver on every queue connection whose
/// `driver` is `rabbitmq`.
#[derive(Debug, Clone, Copy, Default)]
pub struct RabbitMqQueueServiceProvider;

impl RabbitMqQueueServiceProvider {
    /// The driver name connections refer to (`'driver' => 'rabbitmq'`).
    pub const DRIVER_NAME: &str = "rabbitmq";
}

impl ServiceProvider for RabbitMqQueueServiceProvider {
    fn register(&self, app: &mut Registrar) {
        app.queue().extend(
            Self::DRIVER_NAME,
            |_app: Container, definition: ConnectionDefinition| async move {
                connect_from_settings(definition.settings::<RabbitMqSettings>()?).await
            },
        );
    }
}

/// The factory body: settings to compiled configuration to a connected
/// driver. Connections are lazy (core registry semantics), so this does no
/// broker I/O.
///
/// # Errors
///
/// Fails when the connection carries no `RabbitMqSettings` or the settings
/// do not compile.
pub async fn connect_from_settings(settings: &RabbitMqSettings) -> laravel::Result<RabbitRsDriver> {
    let config = settings.compile()?;
    Ok(RabbitRsDriver::connect(config))
}
