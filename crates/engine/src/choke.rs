//! Upload slot selection API.
pub use underpass_plugin::{Candidate, ChokePolicy};
#[cfg(feature="tit-for-tat")]
pub use underpass_tit_for_tat::{Choker, RECHOKE_EVERY, OPTIMISTIC_EVERY, UPLOAD_SLOTS};

pub(crate) fn default_policy() -> Option<Box<dyn ChokePolicy>> {
    #[cfg(feature="tit-for-tat")]
    { Some(Box::new(Choker::new())) }
    #[cfg(not(feature="tit-for-tat"))]
    { None }
}
