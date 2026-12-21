//! [`StateStore`] inherent impls, split by concern. The store
//! struct, backend enum, and queue model types live in
//! [`super`]; this module only adds the method impls.

mod admission;
mod backend;
mod lifecycle;
mod operator;
mod transitions;
