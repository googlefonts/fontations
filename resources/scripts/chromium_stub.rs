// Minimal stub for Chromium's GN-only `chromium::import!` macro and the
// first-party crates it imports (currently `//base:safe_conversions`).

#[macro_export]
macro_rules! import {
    ($($tt:tt)*) => {
        #[allow(unused_imports)]
        use $crate::*;
    };
}

pub mod safe_conversions {
    pub trait IntCast: Sized {
        fn wrapping_as<T>(self) -> T {
            unimplemented!()
        }
        fn saturating_as<T>(self) -> T {
            unimplemented!()
        }
        fn checked_as<T>(self) -> Option<T> {
            unimplemented!()
        }
        fn strict_as<T>(self) -> T {
            unimplemented!()
        }
    }
    impl<S> IntCast for S {}
}
