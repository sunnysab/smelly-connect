use smelly_connect::error::LoginRejection;
use smelly_connect::kernel::control::{
    ControlParseError, parse_login_auth_challenge, parse_login_success, parse_resource_document,
};

#[test]
fn login_auth_challenge_extracts_required_fields() {
    let body = include_str!("fixtures/login_auth_requires_captcha.xml");
    let parsed = parse_login_auth_challenge(body).unwrap();
    assert_eq!(parsed.twfid, "dummy-twfid");
    assert!(parsed.requires_captcha);
    assert_eq!(parsed.legacy_cipher_hint.as_deref(), Some("RC4-SHA"));
}

#[test]
fn login_success_preserves_twfid_fallback_behavior() {
    let body = "<Response><Result>1</Result></Response>";
    let twfid = parse_login_success(body, "previous-twfid").unwrap();
    assert_eq!(twfid, "previous-twfid");
}

#[test]
fn login_failure_keeps_result_and_cdata_message_only() {
    let body = include_str!("fixtures/login_psw_rejected.xml");
    let err = parse_login_success(body, "previous-twfid").unwrap_err();
    let ControlParseError::MissingSuccessMarker(rejection) = err else {
        panic!("unexpected error: {err:?}");
    };
    assert_eq!(
        rejection,
        LoginRejection {
            result: Some("0".to_string()),
            message: Some("当前在线用户数已达上限".to_string()),
        }
    );
    assert!(!rejection.to_string().contains("rejected-twfid"));
}

#[test]
fn login_failure_without_result_tag_has_no_verdict() {
    let err = parse_login_success("<html>502 Bad Gateway</html>", "previous-twfid").unwrap_err();
    let ControlParseError::MissingSuccessMarker(rejection) = err else {
        panic!("unexpected error: {err:?}");
    };
    assert_eq!(rejection, LoginRejection::default());
    assert!(!rejection.has_verdict());
}

#[test]
fn login_failure_message_is_truncated() {
    let long = "错".repeat(300);
    let body = format!("<Response><Result>0</Result><Message>{long}</Message></Response>");
    let err = parse_login_success(&body, "previous-twfid").unwrap_err();
    let ControlParseError::MissingSuccessMarker(rejection) = err else {
        panic!("unexpected error: {err:?}");
    };
    let message = rejection.message.unwrap();
    assert_eq!(message, format!("{}...", "错".repeat(256)));
}

#[test]
fn resource_document_reuses_existing_resource_shape() {
    let body = include_str!("fixtures/resource_sample.xml");
    let parsed = parse_resource_document(body).unwrap();
    assert!(parsed.domain_rules.contains_key("zju.edu.cn"));
    assert!(!parsed.ip_rules.is_empty());
}
