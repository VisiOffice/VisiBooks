//! Pure AWS SNS envelope validation, canonical signing string construction,
//! and AWS SES delivery/bounce/complaint/open/click event parsing.
//!
//! No I/O, no clock, no database.

use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};
use thiserror::Error;
use url::Url;

use crate::mail::{DeliveryStatus, SuppressionReason};

#[derive(Debug, Clone, PartialEq, Eq, Error)]
pub enum SnsValidationError {
    #[error("invalid SNS signing certificate URL: {0}")]
    InvalidCertUrl(String),
    #[error("invalid SNS subscribe URL: {0}")]
    InvalidSubscribeUrl(String),
    #[error("unsupported SNS SignatureVersion {0:?} (expected \"1\" or \"2\")")]
    UnsupportedSignatureVersion(String),
    #[error("unsupported SNS message Type {0:?}")]
    UnsupportedMessageType(String),
    #[error("missing required SNS field {0:?}")]
    MissingField(&'static str),
}

/// Signature algorithm selected by AWS SNS `SignatureVersion`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SnsSignatureAlgorithm {
    /// `SignatureVersion: "1"` (SHA1WithRSA).
    Sha1WithRsa,
    /// `SignatureVersion: "2"` (SHA256WithRSA).
    Sha256WithRsa,
}

/// Parsed AWS SNS HTTP/HTTPS webhook envelope.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize, Serialize)]
pub struct SnsEnvelope {
    #[serde(rename = "Type")]
    pub message_type: String,
    #[serde(rename = "MessageId")]
    pub message_id: String,
    #[serde(rename = "TopicArn")]
    pub topic_arn: String,
    #[serde(rename = "Subject", default)]
    pub subject: Option<String>,
    #[serde(rename = "Message")]
    pub message: String,
    #[serde(rename = "Timestamp")]
    pub timestamp: String,
    #[serde(rename = "SignatureVersion")]
    pub signature_version: String,
    #[serde(rename = "Signature")]
    pub signature: String,
    #[serde(rename = "SigningCertURL")]
    pub signing_cert_url: String,
    #[serde(rename = "SubscribeURL", default)]
    pub subscribe_url: Option<String>,
    #[serde(rename = "Token", default)]
    pub token: Option<String>,
}

impl SnsEnvelope {
    pub fn signature_algorithm(&self) -> Result<SnsSignatureAlgorithm, SnsValidationError> {
        match self.signature_version.as_str() {
            "1" => Ok(SnsSignatureAlgorithm::Sha1WithRsa),
            "2" => Ok(SnsSignatureAlgorithm::Sha256WithRsa),
            other => Err(SnsValidationError::UnsupportedSignatureVersion(other.to_owned())),
        }
    }

    /// Builds the exact AWS SNS canonical string-to-sign per the AWS SNS
    /// signature verification specification.
    pub fn canonical_string_to_sign(&self) -> Result<String, SnsValidationError> {
        let mut out = String::new();
        match self.message_type.as_str() {
            "Notification" => {
                push_sns_field(&mut out, "Message", &self.message);
                push_sns_field(&mut out, "MessageId", &self.message_id);
                if let Some(ref subject) = self.subject {
                    push_sns_field(&mut out, "Subject", subject);
                }
                push_sns_field(&mut out, "Timestamp", &self.timestamp);
                push_sns_field(&mut out, "TopicArn", &self.topic_arn);
                push_sns_field(&mut out, "Type", &self.message_type);
            }
            "SubscriptionConfirmation" | "UnsubscribeConfirmation" => {
                let subscribe_url = self
                    .subscribe_url
                    .as_deref()
                    .ok_or(SnsValidationError::MissingField("SubscribeURL"))?;
                let token = self
                    .token
                    .as_deref()
                    .ok_or(SnsValidationError::MissingField("Token"))?;
                push_sns_field(&mut out, "Message", &self.message);
                push_sns_field(&mut out, "MessageId", &self.message_id);
                push_sns_field(&mut out, "SubscribeURL", subscribe_url);
                push_sns_field(&mut out, "Timestamp", &self.timestamp);
                push_sns_field(&mut out, "Token", token);
                push_sns_field(&mut out, "TopicArn", &self.topic_arn);
                push_sns_field(&mut out, "Type", &self.message_type);
            }
            other => return Err(SnsValidationError::UnsupportedMessageType(other.to_owned())),
        }
        Ok(out)
    }
}

fn push_sns_field(out: &mut String, key: &str, value: &str) {
    out.push_str(key);
    out.push('\n');
    out.push_str(value);
    out.push('\n');
}

/// Validates that an SNS signing certificate URL is strictly HTTPS on an
/// `sns.<region>.amazonaws.com` host, with no userinfo, no non-default port,
/// no path traversal, and a `.pem` path.
pub fn validate_sns_cert_url(raw: &str) -> Result<Url, SnsValidationError> {
    let url = validate_sns_aws_url(raw, true)?;
    if !url.path().ends_with(".pem") {
        return Err(SnsValidationError::InvalidCertUrl(
            "signing certificate path must end with .pem".into(),
        ));
    }
    if url.query().is_some() || url.fragment().is_some() {
        return Err(SnsValidationError::InvalidCertUrl(
            "signing certificate URL must not include query or fragment".into(),
        ));
    }
    Ok(url)
}

/// Validates that an SNS `SubscribeURL` is strictly HTTPS on an
/// `sns.<region>.amazonaws.com` host with no userinfo or non-default port.
pub fn validate_sns_subscribe_url(raw: &str) -> Result<Url, SnsValidationError> {
    validate_sns_aws_url(raw, false)
}

fn validate_sns_aws_url(raw: &str, is_cert: bool) -> Result<Url, SnsValidationError> {
    let make_err = |msg: String| {
        if is_cert {
            SnsValidationError::InvalidCertUrl(msg)
        } else {
            SnsValidationError::InvalidSubscribeUrl(msg)
        }
    };

    let url = Url::parse(raw.trim()).map_err(|e| make_err(e.to_string()))?;
    if url.scheme() != "https" {
        return Err(make_err("scheme must be https".into()));
    }
    if !url.username().is_empty() || url.password().is_some() {
        return Err(make_err("URL must not contain userinfo".into()));
    }
    if url.port().is_some() {
        return Err(make_err("URL must use the default HTTPS port".into()));
    }
    let Some(host) = url.host_str() else {
        return Err(make_err("URL must have a host".into()));
    };
    if !is_valid_sns_host(host) {
        return Err(make_err(format!(
            "host {host:?} is not an sns.<region>.amazonaws.com host"
        )));
    }
    if let Some(segments) = url.path_segments() {
        for seg in segments {
            if seg == ".." || seg == "." {
                return Err(make_err("URL path must not contain traversal segments".into()));
            }
        }
    }
    Ok(url)
}

fn is_valid_sns_host(host: &str) -> bool {
    let Some(rest) = host.strip_prefix("sns.") else {
        return false;
    };
    let Some(region) = rest.strip_suffix(".amazonaws.com") else {
        return false;
    };
    if region.is_empty() || region.starts_with('-') || region.ends_with('-') {
        return false;
    }
    region.bytes().all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-')
}

// ── SES Notification Payload Parsing ──────────────────────────────────────────

#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
pub struct SesHeader {
    pub name: String,
    pub value: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SesMail {
    pub message_id: String,
    #[serde(default)]
    pub destination: Vec<String>,
    #[serde(default)]
    pub headers: Vec<SesHeader>,
}

impl SesMail {
    /// Returns a case-preserving header lookup map plus case-insensitive lookup.
    pub fn header(&self, name: &str) -> Option<&str> {
        self.headers
            .iter()
            .find(|h| h.name.eq_ignore_ascii_case(name))
            .map(|h| h.value.as_str())
    }

    pub fn headers_map(&self) -> BTreeMap<String, String> {
        self.headers
            .iter()
            .map(|h| (h.name.clone(), h.value.clone()))
            .collect()
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SesDelivery {
    #[serde(default)]
    pub timestamp: Option<String>,
    #[serde(default)]
    pub recipients: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SesBouncedRecipient {
    pub email_address: String,
    #[serde(default)]
    pub status: Option<String>,
    #[serde(default)]
    pub diagnostic_code: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SesBounce {
    #[serde(default)]
    pub bounce_type: Option<String>,
    #[serde(default)]
    pub bounce_sub_type: Option<String>,
    #[serde(default)]
    pub bounced_recipients: Vec<SesBouncedRecipient>,
    #[serde(default)]
    pub timestamp: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SesComplainedRecipient {
    pub email_address: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SesComplaint {
    #[serde(default)]
    pub complaint_feedback_type: Option<String>,
    #[serde(default)]
    pub complained_recipients: Vec<SesComplainedRecipient>,
    #[serde(default)]
    pub timestamp: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SesOpen {
    #[serde(default)]
    pub ip_address: Option<String>,
    #[serde(default)]
    pub user_agent: Option<String>,
    #[serde(default)]
    pub timestamp: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SesClick {
    #[serde(default)]
    pub link: Option<String>,
    #[serde(default)]
    pub ip_address: Option<String>,
    #[serde(default)]
    pub user_agent: Option<String>,
    #[serde(default)]
    pub timestamp: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SesReject {
    #[serde(default)]
    pub reason: Option<String>,
}

/// Parsed AWS SES event notification (supports both SES Event Publishing
/// `eventType` and classic SES `notificationType`).
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SesEventNotification {
    #[serde(default)]
    pub event_type: Option<String>,
    #[serde(default)]
    pub notification_type: Option<String>,
    pub mail: SesMail,
    #[serde(default)]
    pub delivery: Option<SesDelivery>,
    #[serde(default)]
    pub bounce: Option<SesBounce>,
    #[serde(default)]
    pub complaint: Option<SesComplaint>,
    #[serde(default)]
    pub open: Option<SesOpen>,
    #[serde(default)]
    pub click: Option<SesClick>,
    #[serde(default)]
    pub reject: Option<SesReject>,
}

/// One recipient address that should be added to the email suppression list.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SuppressionTarget {
    pub email_lower: String,
    pub reason: SuppressionReason,
    pub bounce_type: Option<String>,
    pub bounce_subtype: Option<String>,
    pub complaint_type: Option<String>,
}

impl SesEventNotification {
    /// Returns the canonical SES event type string (`"Delivery"`, `"Bounce"`,
    /// `"Complaint"`, `"Open"`, `"Click"`, `"Reject"`, etc.).
    pub fn kind(&self) -> Option<&str> {
        self.event_type
            .as_deref()
            .or(self.notification_type.as_deref())
    }

    /// Maps the SES event to an outbox `delivery_status` update, if any.
    pub fn delivery_status_update(&self) -> Option<DeliveryStatus> {
        match self.kind()? {
            "Delivery" => Some(DeliveryStatus::Delivered),
            "Bounce" => Some(DeliveryStatus::Bounced),
            "Complaint" => Some(DeliveryStatus::Complained),
            "Reject" => Some(DeliveryStatus::Rejected),
            _ => None,
        }
    }

    /// Returns the recipient addresses that must be permanently suppressed from
    /// future sends.
    ///
    /// - Permanent (`"Permanent"`) bounces suppress every bounced recipient.
    /// - Transient (`"Transient"`) or `"Undetermined"` bounces are NOT
    ///   permanently suppressed (soft bounce, e.g. full mailbox).
    /// - Complaints always suppress every complained recipient.
    pub fn suppression_targets(&self) -> Vec<SuppressionTarget> {
        match self.kind() {
            Some("Bounce") => {
                let Some(ref bounce) = self.bounce else {
                    return Vec::new();
                };
                if !bounce
                    .bounce_type
                    .as_deref()
                    .is_some_and(|t| t.eq_ignore_ascii_case("Permanent"))
                {
                    return Vec::new();
                }
                let mut targets = Vec::new();
                if bounce.bounced_recipients.is_empty() {
                    for addr in &self.mail.destination {
                        let norm = addr.trim().to_ascii_lowercase();
                        if !norm.is_empty() {
                            targets.push(SuppressionTarget {
                                email_lower: norm,
                                reason: SuppressionReason::HardBounce,
                                bounce_type: bounce.bounce_type.clone(),
                                bounce_subtype: bounce.bounce_sub_type.clone(),
                                complaint_type: None,
                            });
                        }
                    }
                } else {
                    for rec in &bounce.bounced_recipients {
                        let norm = rec.email_address.trim().to_ascii_lowercase();
                        if !norm.is_empty() {
                            targets.push(SuppressionTarget {
                                email_lower: norm,
                                reason: SuppressionReason::HardBounce,
                                bounce_type: bounce.bounce_type.clone(),
                                bounce_subtype: bounce.bounce_sub_type.clone(),
                                complaint_type: None,
                            });
                        }
                    }
                }
                targets
            }
            Some("Complaint") => {
                let Some(ref complaint) = self.complaint else {
                    return Vec::new();
                };
                let mut targets = Vec::new();
                if complaint.complained_recipients.is_empty() {
                    for addr in &self.mail.destination {
                        let norm = addr.trim().to_ascii_lowercase();
                        if !norm.is_empty() {
                            targets.push(SuppressionTarget {
                                email_lower: norm,
                                reason: SuppressionReason::Complaint,
                                bounce_type: None,
                                bounce_subtype: None,
                                complaint_type: complaint.complaint_feedback_type.clone(),
                            });
                        }
                    }
                } else {
                    for rec in &complaint.complained_recipients {
                        let norm = rec.email_address.trim().to_ascii_lowercase();
                        if !norm.is_empty() {
                            targets.push(SuppressionTarget {
                                email_lower: norm,
                                reason: SuppressionReason::Complaint,
                                bounce_type: None,
                                bounce_subtype: None,
                                complaint_type: complaint.complaint_feedback_type.clone(),
                            });
                        }
                    }
                }
                targets
            }
            _ => Vec::new(),
        }
    }

    /// Best-effort primary recipient for event payloads.
    pub fn primary_recipient(&self) -> Option<&str> {
        match self.kind() {
            Some("Delivery") => self
                .delivery
                .as_ref()
                .and_then(|d| d.recipients.first().map(String::as_str))
                .or_else(|| self.mail.destination.first().map(String::as_str)),
            Some("Bounce") => self
                .bounce
                .as_ref()
                .and_then(|b| b.bounced_recipients.first().map(|r| r.email_address.as_str()))
                .or_else(|| self.mail.destination.first().map(String::as_str)),
            Some("Complaint") => self
                .complaint
                .as_ref()
                .and_then(|c| c.complained_recipients.first().map(|r| r.email_address.as_str()))
                .or_else(|| self.mail.destination.first().map(String::as_str)),
            _ => self.mail.destination.first().map(String::as_str),
        }
    }

    /// Human-readable error/diagnostic summary for bounces, complaints, or rejects.
    pub fn diagnostic_summary(&self) -> Option<String> {
        match self.kind()? {
            "Bounce" => {
                let b = self.bounce.as_ref()?;
                let bt = b.bounce_type.as_deref().unwrap_or("Unknown");
                let sub = b.bounce_sub_type.as_deref().unwrap_or("General");
                let diag = b
                    .bounced_recipients
                    .iter()
                    .find_map(|r| r.diagnostic_code.as_deref())
                    .map(str::trim)
                    .filter(|s| !s.is_empty());
                match diag {
                    Some(d) => Some(format!("bounce ({bt}/{sub}): {d}")),
                    None => Some(format!("bounce ({bt}/{sub})")),
                }
            }
            "Complaint" => {
                let c = self.complaint.as_ref()?;
                let ft = c.complaint_feedback_type.as_deref().unwrap_or("abuse");
                Some(format!("complaint ({ft})"))
            }
            "Reject" => {
                let reason = self
                    .reject
                    .as_ref()
                    .and_then(|r| r.reason.as_deref())
                    .unwrap_or("rejected");
                Some(format!("reject: {reason}"))
            }
            _ => None,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn validates_sns_cert_url_strictly() {
        assert!(
            validate_sns_cert_url("https://sns.us-east-1.amazonaws.com/SimpleNotificationService-1234.pem").is_ok()
        );
        assert!(
            validate_sns_cert_url("https://sns.eu-central-1.amazonaws.com/SimpleNotificationService-abcd.pem").is_ok()
        );

        // Reject HTTP, wrong host, subdomain spoofing, port, userinfo, non-.pem, query.
        for bad in [
            "http://sns.us-east-1.amazonaws.com/SimpleNotificationService-1234.pem",
            "https://evil.example.test/cert.pem",
            "https://sns.us-east-1.amazonaws.com.evil.test/cert.pem",
            "https://sns..amazonaws.com/cert.pem",
            "https://sns.-us-east-1.amazonaws.com/cert.pem",
            "https://sns.us-east-1.amazonaws.com:8443/cert.pem",
            "https://user@sns.us-east-1.amazonaws.com/cert.pem",
            "https://sns.us-east-1.amazonaws.com/not-a-cert.txt",
            "https://sns.us-east-1.amazonaws.com/cert.pem?x=1",
            "https://s3.us-east-1.amazonaws.com/bucket/cert.pem",
        ] {
            assert!(validate_sns_cert_url(bad).is_err(), "must reject {bad}");
        }
    }

    #[test]
    fn builds_canonical_string_to_sign_for_notification_and_confirmation() {
        let notif = SnsEnvelope {
            message_type: "Notification".into(),
            message_id: "msg-1".into(),
            topic_arn: "arn:aws:sns:us-east-1:123456789012:ses-events".into(),
            subject: Some("SES Event".into()),
            message: r#"{"eventType":"Delivery"}"#.into(),
            timestamp: "2026-03-26T12:00:00.000Z".into(),
            signature_version: "2".into(),
            signature: "c2ln".into(),
            signing_cert_url: "https://sns.us-east-1.amazonaws.com/SimpleNotificationService-1.pem".into(),
            subscribe_url: None,
            token: None,
        };
        assert_eq!(
            notif.canonical_string_to_sign().unwrap(),
            "Message\n{\"eventType\":\"Delivery\"}\n\
             MessageId\nmsg-1\n\
             Subject\nSES Event\n\
             Timestamp\n2026-03-26T12:00:00.000Z\n\
             TopicArn\narn:aws:sns:us-east-1:123456789012:ses-events\n\
             Type\nNotification\n"
        );

        let mut no_subject = notif.clone();
        no_subject.subject = None;
        assert!(!no_subject.canonical_string_to_sign().unwrap().contains("Subject\n"));

        let confirm = SnsEnvelope {
            message_type: "SubscriptionConfirmation".into(),
            message_id: "msg-2".into(),
            topic_arn: "arn:aws:sns:us-east-1:123456789012:ses-events".into(),
            subject: None,
            message: "You have chosen to subscribe".into(),
            timestamp: "2026-03-26T12:00:00.000Z".into(),
            signature_version: "1".into(),
            signature: "c2ln".into(),
            signing_cert_url: "https://sns.us-east-1.amazonaws.com/SimpleNotificationService-1.pem".into(),
            subscribe_url: Some("https://sns.us-east-1.amazonaws.com/?Action=ConfirmSubscription&Token=abc".into()),
            token: Some("abc".into()),
        };
        assert_eq!(
            confirm.canonical_string_to_sign().unwrap(),
            "Message\nYou have chosen to subscribe\n\
             MessageId\nmsg-2\n\
             SubscribeURL\nhttps://sns.us-east-1.amazonaws.com/?Action=ConfirmSubscription&Token=abc\n\
             Timestamp\n2026-03-26T12:00:00.000Z\n\
             Token\nabc\n\
             TopicArn\narn:aws:sns:us-east-1:123456789012:ses-events\n\
             Type\nSubscriptionConfirmation\n"
        );
    }

    #[test]
    fn suppresses_only_permanent_bounces_and_complaints() {
        let hard_bounce: SesEventNotification = serde_json::from_str(
            r#"{
                "eventType": "Bounce",
                "mail": { "messageId": "ses-1", "destination": ["Bad@Example.Test"] },
                "bounce": {
                    "bounceType": "Permanent",
                    "bounceSubType": "General",
                    "bouncedRecipients": [{ "emailAddress": "Bad@Example.Test", "diagnosticCode": "550 5.1.1 user unknown" }]
                }
            }"#,
        )
        .unwrap();
        let targets = hard_bounce.suppression_targets();
        assert_eq!(targets.len(), 1);
        assert_eq!(targets[0].email_lower, "bad@example.test");
        assert_eq!(targets[0].reason, SuppressionReason::HardBounce);

        let soft_bounce: SesEventNotification = serde_json::from_str(
            r#"{
                "eventType": "Bounce",
                "mail": { "messageId": "ses-2", "destination": ["full@example.test"] },
                "bounce": {
                    "bounceType": "Transient",
                    "bounceSubType": "MailboxFull",
                    "bouncedRecipients": [{ "emailAddress": "full@example.test" }]
                }
            }"#,
        )
        .unwrap();
        assert!(soft_bounce.suppression_targets().is_empty());

        let complaint: SesEventNotification = serde_json::from_str(
            r#"{
                "notificationType": "Complaint",
                "mail": { "messageId": "ses-3", "destination": ["spam@example.test"] },
                "complaint": {
                    "complaintFeedbackType": "abuse",
                    "complainedRecipients": [{ "emailAddress": "Spam@Example.Test" }]
                }
            }"#,
        )
        .unwrap();
        let targets = complaint.suppression_targets();
        assert_eq!(targets.len(), 1);
        assert_eq!(targets[0].email_lower, "spam@example.test");
        assert_eq!(targets[0].reason, SuppressionReason::Complaint);
    }
}
