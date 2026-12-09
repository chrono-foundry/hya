//! `hya-api` — the hya v2 dual-protocol contract crate.
#![deny(missing_docs)]

pub mod cursor;
pub mod error;
pub mod protobuf;
#[path = "../../hya-native-v3-wire/src/protojson.rs"]
pub(crate) mod protojson;
#[cfg(feature = "client")]
#[allow(missing_docs)]
pub mod sdk;

/// Generated protobuf code for the `hya.v2` contract.
pub mod generated {
    #![allow(missing_docs, clippy::all)]
    /// The `hya` proto package.
    pub mod hya {
        /// The `hya.v2` proto package and canonical protojson serde impls.
        pub mod v2 {
            include!("gen/hya.v2.rs");
            include!("gen/hya.v2.serde.rs");
        }
    }
}
pub use generated::hya::v2;

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used)]
    use super::*;

    #[test]
    fn question_batch_is_not_a_legacy_question_on_the_wire() {
        use prost::Message;
        use v2::respond_interaction_request::Response;

        // The pre-batch server recognizes the question response at tag 3.
        #[derive(Clone, PartialEq, Message)]
        struct LegacyRequest {
            #[prost(string, tag = "1")]
            request: String,
            #[prost(message, optional, tag = "3")]
            question: Option<LegacyQuestion>,
        }

        #[derive(Clone, PartialEq, Message)]
        struct LegacyQuestion {
            #[prost(string, tag = "1")]
            answer: String,
            #[prost(bool, tag = "2")]
            rejected: bool,
        }

        let single = v2::RespondInteractionRequest {
            request: "ask".into(),
            response: Some(Response::Question(v2::QuestionResponse {
                answer: "blue".into(),
                rejected: false,
            })),
        };
        let legacy = LegacyRequest::decode(single.encode_to_vec().as_slice()).unwrap();
        assert_eq!(legacy.question.as_ref().unwrap().answer, "blue");
        assert_eq!(
            v2::RespondInteractionRequest::decode(legacy.encode_to_vec().as_slice()).unwrap(),
            single
        );

        let batch = v2::RespondInteractionRequest {
            request: "ask".into(),
            response: Some(Response::QuestionBatch(v2::QuestionBatchResponse {
                answers: vec![
                    v2::QuestionAnswer {
                        labels: vec!["blue".into()],
                    },
                    v2::QuestionAnswer {
                        labels: vec!["ship it".into()],
                    },
                ],
            })),
        };
        let wire = batch.encode_to_vec();
        assert_eq!(
            v2::RespondInteractionRequest::decode(wire.as_slice()).unwrap(),
            batch
        );
        let legacy = LegacyRequest::decode(wire.as_slice()).unwrap();
        assert_eq!(legacy.request, "ask");
        assert_eq!(
            legacy.question, None,
            "legacy server must see a missing response"
        );
    }

    #[test]
    fn v2_protojson_round_trips_messages_enums_bytes_and_oneofs() {
        // 64-bit string encoding, enum string names, camelCase + snake_case aliases, oneofs, bytes.
        let ev = v2::StreamEvent {
            seq: 9_007_199_254_740_993,
            session: "s1".into(),
            time_recorded: Some(protobuf::Timestamp {
                seconds: 0,
                nanos: 0,
            }),
            payload: Some(v2::stream_event::Payload::SessionDeleted(
                v2::SessionDeleted {},
            )),
        };
        let json = serde_json::to_value(&ev).unwrap();
        assert_eq!(json["seq"], "9007199254740993");
        assert_eq!(json["timeRecorded"], "1970-01-01T00:00:00+00:00");
        assert_eq!(json["sessionDeleted"], serde_json::json!({}));
        assert_eq!(serde_json::from_value::<v2::StreamEvent>(json).unwrap(), ev);

        // PTY oneof with base64 bytes + unknown field denial on v2.
        let pty = v2::PtyServerFrame {
            frame: Some(v2::pty_server_frame::Frame::Output(vec![0xff, 0x00])),
        };
        let pty_json = serde_json::to_value(&pty).unwrap();
        assert_eq!(pty_json, serde_json::json!({"output": "/wA="}));
        assert_eq!(
            serde_json::from_value::<v2::PtyServerFrame>(pty_json).unwrap(),
            pty
        );
        assert!(serde_json::from_str::<v2::SessionInfo>(r#"{"unknownField": 1}"#).is_err());

        // Enum round-trip by name and integer + default omission.
        let req = v2::CreateSessionRequest {
            kind: v2::SessionKind::Temporary as i32,
            ..Default::default()
        };
        let req_json = serde_json::to_value(&req).unwrap();
        assert_eq!(
            req_json,
            serde_json::json!({"kind": "SESSION_KIND_TEMPORARY"})
        );
        assert_eq!(
            serde_json::from_value::<v2::CreateSessionRequest>(req_json).unwrap(),
            req
        );
        assert_eq!(
            serde_json::from_str::<v2::CreateSessionRequest>(r#"{"kind": 2}"#).unwrap(),
            req
        );
    }

    #[test]
    fn v2_protojson_matches_pbjson_edge_cases() {
        // 1. Reject floating-point tokens for integer fields; accept exact int and string forms.
        assert!(
            serde_json::from_str::<v2::StreamEvent>(r#"{"seq": 9007199254740993.0}"#).is_err(),
            "float token must not round into u64"
        );
        assert!(
            serde_json::from_str::<v2::StreamEvent>(r#"{"seq": 1.0}"#).is_err(),
            "float token must be rejected for integer fields"
        );
        assert_eq!(
            serde_json::from_str::<v2::StreamEvent>(r#"{"seq": 9007199254740993}"#)
                .unwrap()
                .seq,
            9_007_199_254_740_993
        );
        assert_eq!(
            serde_json::from_str::<v2::StreamEvent>(r#"{"seq": "9007199254740993"}"#)
                .unwrap()
                .seq,
            9_007_199_254_740_993
        );

        // 2. Reject positional JSON arrays for protobuf messages.
        assert!(serde_json::from_str::<v2::CreateSessionRequest>("[]").is_err());
        assert!(serde_json::from_str::<v2::CreateSessionRequest>(r#"["agent-name"]"#).is_err());
        assert!(serde_json::from_str::<v2::SessionDeleted>("[]").is_err());
        assert!(serde_json::from_str::<v2::PtyServerFrame>("[]").is_err());

        // 3. Exact pbjson null & duplicate-field semantics.
        assert!(serde_json::from_str::<v2::CreateSessionRequest>(r#"{"agent": null}"#).is_err());
        assert!(serde_json::from_str::<v2::ListSessionsResponse>(r#"{"sessions": null}"#).is_err());
        assert!(
            serde_json::from_str::<v2::SetProviderAuthRequest>(r#"{"directory": null}"#).is_err()
        );
        let req = serde_json::from_str::<v2::CreateSessionRequest>(
            r#"{"workdir": null, "workdir": "/tmp"}"#,
        )
        .unwrap();
        assert_eq!(req.workdir.as_deref(), Some("/tmp"));
        assert!(
            serde_json::from_str::<v2::CreateSessionRequest>(
                r#"{"workdir": "/tmp", "workdir": null}"#
            )
            .is_err()
        );
        assert!(
            serde_json::from_str::<v2::PtyServerFrame>(r#"{"exit": 0, "output": null}"#).is_err()
        );
        assert_eq!(
            serde_json::from_str::<v2::PtyServerFrame>(r#"{"output": null, "exit": 0}"#).unwrap(),
            v2::PtyServerFrame {
                frame: Some(v2::pty_server_frame::Frame::Exit(0)),
            }
        );

        // 4. Indifferent base64 padding on decode; canonical padded standard base64 on encode.
        let decoded = serde_json::from_str::<v2::PtyServerFrame>(r#"{"output": "Zg="}"#).unwrap();
        assert_eq!(
            decoded,
            v2::PtyServerFrame {
                frame: Some(v2::pty_server_frame::Frame::Output(vec![0x66])),
            }
        );
        assert_eq!(
            serde_json::to_value(decoded).unwrap(),
            serde_json::json!({"output": "Zg=="})
        );
        // URL-safe base64 with indifferent padding also decodes.
        let url_decoded =
            serde_json::from_str::<v2::PtyServerFrame>(r#"{"output": "_wA"}"#).unwrap();
        assert_eq!(
            url_decoded,
            v2::PtyServerFrame {
                frame: Some(v2::pty_server_frame::Frame::Output(vec![0xff, 0x00])),
            }
        );

        // 5. Unknown-field and invalid-enum diagnostics name accepted fields / variants.
        let unknown_err = serde_json::from_str::<v2::CreateSessionRequest>(r#"{"agnt": "build"}"#)
            .unwrap_err()
            .to_string();
        assert!(unknown_err.contains("agnt"), "{unknown_err}");
        assert!(unknown_err.contains("agent"), "{unknown_err}");
        assert!(unknown_err.contains("projectId"), "{unknown_err}");
        assert!(
            !unknown_err.contains("there are no fields"),
            "{unknown_err}"
        );

        let oneof_unknown = serde_json::from_str::<v2::PtyServerFrame>(r#"{"bogus": 1}"#)
            .unwrap_err()
            .to_string();
        assert!(oneof_unknown.contains("output"), "{oneof_unknown}");
        assert!(oneof_unknown.contains("uploadFailed"), "{oneof_unknown}");

        let bad_enum_str =
            serde_json::from_str::<v2::CreateSessionRequest>(r#"{"kind": "TEMPORARY"}"#)
                .unwrap_err()
                .to_string();
        assert!(
            bad_enum_str.contains("SESSION_KIND_TEMPORARY"),
            "{bad_enum_str}"
        );
        assert!(
            bad_enum_str.contains("SESSION_KIND_PROJECT"),
            "{bad_enum_str}"
        );

        for raw in [r#"{"kind": 99}"#, r#"{"kind": -1}"#] {
            let bad_enum_num = serde_json::from_str::<v2::CreateSessionRequest>(raw)
                .unwrap_err()
                .to_string();
            assert!(
                bad_enum_num.contains("SESSION_KIND_TEMPORARY"),
                "{bad_enum_num}"
            );
        }
    }
}
