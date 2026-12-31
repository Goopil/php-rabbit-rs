//! Consumer multiplexing and scheduling primitives.

pub mod actor;
pub mod attempts;
pub mod composite;
pub mod delivery;
mod prefetch;
pub mod set;

mod scheduler;

pub use attempts::{
    APPLICATION_ATTEMPTS_HEADER, AttemptsError, AttemptsErrorKind, AttemptsResolver,
    DEFAULT_MAX_ATTEMPTS,
};
pub use composite::ConsumerHandle;
pub use delivery::{
    ConsumerError, ConsumerErrorKind, Delivery, DeliveryState, DeliveryTokenInner, Headers,
    MessageId, PauseCause, Settlement, SettlementError, SettlementErrorKind,
};
pub use prefetch::PrefetchStat;
pub use scheduler::{SubscriptionId, SubscriptionPolicy, WeightedFairScheduler};
pub use set::{ConsumerSet, ConsumerSetHandle, PauseReason, PausedSubscription, Subscription};
