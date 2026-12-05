//! Stable error model shared by the HTTP and gRPC v2 bindings.

use std::fmt;

macro_rules! wire_codes {
    ($($variant:ident => ($wire:literal, $http:literal, $grpc:ident)),+ $(,)?) => {
        /// Stable machine-readable error code for the v2 contract.
        #[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
        pub enum Code {
            $(
                #[doc = concat!("Wire error code `", $wire, "`.")]
                $variant,
            )+
        }

        impl Code {
            /// Stable wire string for the code.
            #[must_use]
            pub const fn as_str(&self) -> &'static str {
                match self { $(Self::$variant => $wire),+ }
            }

            /// Look up a stable wire code shared by transport adapters.
            #[must_use]
            pub fn from_wire(value: &str) -> Option<Self> {
                match value { $($wire => Some(Self::$variant),)+ _ => None }
            }

            /// Canonical HTTP status for the code.
            #[must_use]
            pub fn http_status(&self) -> u16 {
                match self { $(Self::$variant => $http),+ }
            }

            /// Canonical gRPC status code for the error code.
            #[must_use]
            pub fn grpc_code(&self) -> tonic::Code {
                match self { $(Self::$variant => tonic::Code::$grpc),+ }
            }
        }
    };
}

wire_codes! {
    InvalidArgument          => ("invalid_argument",              400, InvalidArgument),
    NotFound                 => ("not_found",                     404, NotFound),
    SessionNotFound          => ("session_not_found",             404, NotFound),
    PermissionDenied         => ("permission_denied",             403, PermissionDenied),
    ProjectUntrusted         => ("project_untrusted",             403, PermissionDenied),
    SessionBusy              => ("session_busy",                  409, FailedPrecondition),
    FailedPrecondition       => ("failed_precondition",           409, FailedPrecondition),
    Conflict                 => ("conflict",                      409, FailedPrecondition),
    Unavailable              => ("unavailable",                   503, Unavailable),
    Overloaded               => ("overloaded",                    429, ResourceExhausted),
    Internal                 => ("internal",                      500, Internal),
    BundleApiNotFound        => ("bundle_api_not_found",          404, NotFound),
    BundleApiMethodNotAllowed => ("bundle_api_method_not_allowed", 405, Unimplemented),
    BundleApiBadRequest      => ("bundle_api_bad_request",        400, InvalidArgument),
    BundleApiFailed          => ("bundle_api_failed",             502, Unavailable),
}

impl fmt::Display for Code {
    fn fmt(&self, fmt: &mut fmt::Formatter<'_>) -> fmt::Result {
        fmt.write_str(self.as_str())
    }
}

#[cfg(test)]
mod tests {
    use super::Code;

    #[test]
    fn wire_codes_round_trip_and_map_transports() {
        for (code, wire, http, grpc) in [
            (
                Code::InvalidArgument,
                "invalid_argument",
                400,
                tonic::Code::InvalidArgument,
            ),
            (Code::NotFound, "not_found", 404, tonic::Code::NotFound),
            (
                Code::SessionNotFound,
                "session_not_found",
                404,
                tonic::Code::NotFound,
            ),
            (
                Code::PermissionDenied,
                "permission_denied",
                403,
                tonic::Code::PermissionDenied,
            ),
            (
                Code::ProjectUntrusted,
                "project_untrusted",
                403,
                tonic::Code::PermissionDenied,
            ),
            (
                Code::SessionBusy,
                "session_busy",
                409,
                tonic::Code::FailedPrecondition,
            ),
            (
                Code::FailedPrecondition,
                "failed_precondition",
                409,
                tonic::Code::FailedPrecondition,
            ),
            (
                Code::Conflict,
                "conflict",
                409,
                tonic::Code::FailedPrecondition,
            ),
            (
                Code::Unavailable,
                "unavailable",
                503,
                tonic::Code::Unavailable,
            ),
            (
                Code::Overloaded,
                "overloaded",
                429,
                tonic::Code::ResourceExhausted,
            ),
            (Code::Internal, "internal", 500, tonic::Code::Internal),
            (
                Code::BundleApiNotFound,
                "bundle_api_not_found",
                404,
                tonic::Code::NotFound,
            ),
            (
                Code::BundleApiMethodNotAllowed,
                "bundle_api_method_not_allowed",
                405,
                tonic::Code::Unimplemented,
            ),
            (
                Code::BundleApiBadRequest,
                "bundle_api_bad_request",
                400,
                tonic::Code::InvalidArgument,
            ),
            (
                Code::BundleApiFailed,
                "bundle_api_failed",
                502,
                tonic::Code::Unavailable,
            ),
        ] {
            assert_eq!(code.as_str(), wire);
            assert_eq!(Code::from_wire(wire), Some(code));
            assert_eq!(code.http_status(), http);
            assert_eq!(code.grpc_code(), grpc);
        }
        assert_eq!(Code::from_wire("unknown"), None);
    }
}
