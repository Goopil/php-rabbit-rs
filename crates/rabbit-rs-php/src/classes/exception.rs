use ext_php_rs::{
    flags::ClassFlags,
    prelude::{PhpException, PhpResult, php_class, php_impl},
    zend::ce,
};
use rabbit_rs_core::client::{ClientError, ClientErrorKind};
use rabbit_rs_core::consumer::{ConsumerError, ConsumerErrorKind};

/// Base exception for all `rabbit_rs` native errors.
#[php_class]
#[php(name = "Goopil\\RabbitRs\\Exception")]
#[php(extends(ce = ce::exception, stub = "\\Exception"))]
#[derive(Default)]
pub struct RabbitRsException;

/// Thrown when the bounded publish buffer is full (backpressure): retry
/// with the same message later; already-buffered messages are never dropped.
#[php_class]
#[php(name = "Goopil\\RabbitRs\\BackpressureException")]
#[php(extends(ce = || {
    use ::ext_php_rs::class::RegisteredClass;
    <RabbitRsException as RegisteredClass>::get_metadata().ce()
}, stub = "\\Goopil\\RabbitRs\\Exception"))]
#[php(flags = ClassFlags::Final)]
#[derive(Default)]
pub struct BackpressureException;

#[php_impl]
impl BackpressureException {
    /// Throws a backpressure exception carrying the given message.
    ///
    /// @return never
    pub fn throw(message: String) -> PhpResult<()> {
        Err(PhpException::from_class::<BackpressureException>(message))
    }
}

/// Thrown on broker connection-level failures (transport errors, stale
/// connection generations, source replacement).
#[php_class]
#[php(name = "Goopil\\RabbitRs\\ConnectionException")]
#[php(extends(ce = || {
    use ::ext_php_rs::class::RegisteredClass;
    <RabbitRsException as RegisteredClass>::get_metadata().ce()
}, stub = "\\Goopil\\RabbitRs\\Exception"))]
#[php(flags = ClassFlags::Final)]
#[derive(Default)]
pub struct ConnectionException;

#[php_impl]
impl ConnectionException {
    /// Throws a connection exception carrying the given message; never returns.
    ///
    /// A native exception's message can only be set when the exception is
    /// thrown (the base PHP exception message is written by the throw
    /// machinery), so PHP userland that must surface a connection-level
    /// failure itself — e.g. the Laravel queue draining an async settlement
    /// error — calls this factory instead of constructing the class.
    ///
    /// @return never
    pub fn throw(message: String) -> PhpResult<()> {
        Err(PhpException::from_class::<ConnectionException>(message))
    }
}

/// Builds a base exception value without wrapping it in `PhpResult`.
pub(crate) fn rabbit_exception_message(message: String) -> PhpException {
    PhpException::from_class::<RabbitRsException>(message)
}

pub(crate) fn rabbit_exception<T>(message: impl Into<String>) -> PhpResult<T> {
    Err(PhpException::from_class::<RabbitRsException>(
        message.into(),
    ))
}

pub(crate) fn backpressure_exception<T>(message: &str) -> PhpResult<T> {
    Err(PhpException::from_class::<BackpressureException>(
        message.to_owned(),
    ))
}

pub(crate) fn connection_exception<T>(message: &str) -> PhpResult<T> {
    Err(PhpException::from_class::<ConnectionException>(
        message.to_owned(),
    ))
}

pub(crate) fn client_exception<T>(error: &ClientError) -> PhpResult<T> {
    client_exception_with_message(error, error.to_string())
}

pub(crate) fn client_exception_for_message<T>(
    error: &ClientError,
    message_id: &str,
) -> PhpResult<T> {
    client_exception_with_message(error, format!("message {message_id}: {error}"))
}

fn client_exception_with_message<T>(error: &ClientError, message: String) -> PhpResult<T> {
    match error.kind() {
        ClientErrorKind::Backpressure => {
            Err(PhpException::from_class::<BackpressureException>(message))
        }
        ClientErrorKind::Transport => Err(PhpException::from_class::<ConnectionException>(message)),
        ClientErrorKind::Configuration
        | ClientErrorKind::Publish
        | ClientErrorKind::Consumer
        | ClientErrorKind::Closed => rabbit_exception(message),
    }
}

/// Builds the PHP exception for a consumer error without wrapping it.
pub(crate) fn consumer_exception_message(error: &ConsumerError) -> PhpException {
    let message = error.to_string();
    match error.kind() {
        ConsumerErrorKind::Transport
        | ConsumerErrorKind::StaleGeneration
        | ConsumerErrorKind::SourceReplaced => {
            PhpException::from_class::<ConnectionException>(message)
        }
        ConsumerErrorKind::Closed
        | ConsumerErrorKind::AlreadySettled
        | ConsumerErrorKind::AlreadySettling
        | ConsumerErrorKind::SettlementInProgress
        | ConsumerErrorKind::Publish
        | ConsumerErrorKind::MissingPublisher
        | ConsumerErrorKind::InvalidSubscription
        | ConsumerErrorKind::MaxAttempts
        | ConsumerErrorKind::InvalidDelay => PhpException::from_class::<RabbitRsException>(message),
    }
}

pub(crate) fn consumer_exception<T>(error: &ConsumerError) -> PhpResult<T> {
    Err(consumer_exception_message(error))
}
