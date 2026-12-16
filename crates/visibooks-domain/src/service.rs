//! Pure services catalog rules: field validation/normalization and invoice
//! line default resolution.
//!
//! No I/O, no clock, no database.

use serde::{Deserialize, Serialize};
use thiserror::Error;
use uuid::Uuid;

use crate::Cents;

pub const MAX_NAME_CHARS: usize = 200;
pub const MAX_DESCRIPTION_CHARS: usize = 4_000;
pub const MAX_EXTERNAL_CHARS: usize = 200;

#[derive(Debug, Clone, PartialEq, Eq, Error)]
pub enum ServiceValidationError {
    #[error("name must be 1-{MAX_NAME_CHARS} characters")]
    InvalidName,
    #[error("{field} must be at most {max_chars} characters")]
    FieldTooLong { field: &'static str, max_chars: usize },
    #[error("default_unit_price_cents must be zero or positive")]
    NegativeDefaultUnitPrice,
}

/// Trims and validates a service's required display name.
pub fn normalize_name(raw: &str) -> Result<&str, ServiceValidationError> {
    let trimmed = raw.trim();
    let len = trimmed.chars().count();
    if len == 0 || len > MAX_NAME_CHARS {
        return Err(ServiceValidationError::InvalidName);
    }
    Ok(trimmed)
}

/// Trims an optional text field, storing blank/whitespace-only values as `None`
/// (database `NULL`), and enforces a character length limit.
pub fn normalize_optional_text(
    raw: Option<&str>,
    field: &'static str,
    max_chars: usize,
) -> Result<Option<String>, ServiceValidationError> {
    let Some(trimmed) = raw.map(str::trim).filter(|s| !s.is_empty()) else {
        return Ok(None);
    };
    if trimmed.chars().count() > max_chars {
        return Err(ServiceValidationError::FieldTooLong { field, max_chars });
    }
    Ok(Some(trimmed.to_owned()))
}

/// Validates a service's optional default unit price (must be `>= 0`).
pub fn validate_default_unit_price(price: Option<Cents>) -> Result<Option<Cents>, ServiceValidationError> {
    if let Some(c) = price
        && c.is_negative()
    {
        return Err(ServiceValidationError::NegativeDefaultUnitPrice);
    }
    Ok(price)
}

/// Default line attributes carried by a catalog service.
///
/// Ready for issue #70 (invoices): when an invoice line references a service,
/// any of these fields that the line did not specify fall back to the service's
/// defaults via [`resolve_invoice_line_defaults`].
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ServiceLineDefaults {
    pub default_unit_price: Option<Cents>,
    pub revenue_account_id: Option<Uuid>,
    pub default_tax_rate_id: Option<Uuid>,
}

/// Explicit values supplied on an invoice line before applying service defaults.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct InvoiceLineOverrides {
    pub unit_price: Option<Cents>,
    pub revenue_account_id: Option<Uuid>,
    pub tax_rate_id: Option<Uuid>,
}

/// Resolved unit price, revenue account, and tax rate for an invoice line after
/// falling back to the referenced service's defaults when the line sets none.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ResolvedInvoiceLineDefaults {
    pub unit_price: Option<Cents>,
    pub revenue_account_id: Option<Uuid>,
    pub tax_rate_id: Option<Uuid>,
}

/// Resolves an invoice line's unit price, revenue account, and tax rate from a
/// catalog service when the line omits them.
///
/// Rules:
/// - Any field explicitly set (`Some(_)`) on `line` wins, including an explicit
///   `Some(Cents::ZERO)` unit price override.
/// - Any field unset (`None`) on `line` falls back to the corresponding default
///   on `service` when a service is provided.
/// - When `service` is `None`, the line's own values are returned unchanged.
pub fn resolve_invoice_line_defaults(
    line: InvoiceLineOverrides,
    service: Option<&ServiceLineDefaults>,
) -> ResolvedInvoiceLineDefaults {
    match service {
        Some(svc) => ResolvedInvoiceLineDefaults {
            unit_price: line.unit_price.or(svc.default_unit_price),
            revenue_account_id: line.revenue_account_id.or(svc.revenue_account_id),
            tax_rate_id: line.tax_rate_id.or(svc.default_tax_rate_id),
        },
        None => ResolvedInvoiceLineDefaults {
            unit_price: line.unit_price,
            revenue_account_id: line.revenue_account_id,
            tax_rate_id: line.tax_rate_id,
        },
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use proptest::prelude::*;

    #[test]
    fn normalize_name_and_optional_text_rules() {
        assert_eq!(normalize_name("  Lawn Care  ").unwrap(), "Lawn Care");
        assert_eq!(normalize_name(""), Err(ServiceValidationError::InvalidName));
        assert_eq!(normalize_name("   \t\n "), Err(ServiceValidationError::InvalidName));
        assert_eq!(
            normalize_name(&"a".repeat(MAX_NAME_CHARS)),
            Ok("a".repeat(MAX_NAME_CHARS).as_str())
        );
        assert_eq!(
            normalize_name(&"a".repeat(MAX_NAME_CHARS + 1)),
            Err(ServiceValidationError::InvalidName)
        );

        assert_eq!(
            normalize_optional_text(None, "description", MAX_DESCRIPTION_CHARS).unwrap(),
            None
        );
        assert_eq!(
            normalize_optional_text(Some("   "), "description", MAX_DESCRIPTION_CHARS).unwrap(),
            None
        );
        assert_eq!(
            normalize_optional_text(Some("  Weekly mowing  "), "description", MAX_DESCRIPTION_CHARS).unwrap(),
            Some("Weekly mowing".to_owned())
        );
        assert_eq!(
            normalize_optional_text(
                Some(&"x".repeat(MAX_DESCRIPTION_CHARS + 1)),
                "description",
                MAX_DESCRIPTION_CHARS,
            ),
            Err(ServiceValidationError::FieldTooLong {
                field: "description",
                max_chars: MAX_DESCRIPTION_CHARS,
            })
        );
    }

    #[test]
    fn validate_default_unit_price_allows_zero_and_positive_and_refuses_negative() {
        assert_eq!(validate_default_unit_price(None), Ok(None));
        assert_eq!(validate_default_unit_price(Some(Cents::ZERO)), Ok(Some(Cents::ZERO)));
        assert_eq!(
            validate_default_unit_price(Some(Cents(12_500))),
            Ok(Some(Cents(12_500)))
        );
        assert_eq!(
            validate_default_unit_price(Some(Cents(-1))),
            Err(ServiceValidationError::NegativeDefaultUnitPrice)
        );
    }

    #[test]
    fn resolve_invoice_line_defaults_falls_back_when_line_omits_fields() {
        let rev_acct = Uuid::from_u128(10);
        let tax_rate = Uuid::from_u128(20);
        let service = ServiceLineDefaults {
            default_unit_price: Some(Cents(15_000)),
            revenue_account_id: Some(rev_acct),
            default_tax_rate_id: Some(tax_rate),
        };

        // All unset on line -> all inherited from service.
        let resolved = resolve_invoice_line_defaults(InvoiceLineOverrides::default(), Some(&service));
        assert_eq!(
            resolved,
            ResolvedInvoiceLineDefaults {
                unit_price: Some(Cents(15_000)),
                revenue_account_id: Some(rev_acct),
                tax_rate_id: Some(tax_rate),
            }
        );

        // Explicit line overrides win field-by-field; omitted fields still fall back.
        let line_rev = Uuid::from_u128(30);
        let resolved = resolve_invoice_line_defaults(
            InvoiceLineOverrides {
                unit_price: Some(Cents::ZERO),
                revenue_account_id: Some(line_rev),
                tax_rate_id: None,
            },
            Some(&service),
        );
        assert_eq!(
            resolved,
            ResolvedInvoiceLineDefaults {
                unit_price: Some(Cents::ZERO),
                revenue_account_id: Some(line_rev),
                tax_rate_id: Some(tax_rate),
            }
        );

        // Service with partial defaults leaves remaining unset fields as None.
        let sparse_service = ServiceLineDefaults {
            default_unit_price: None,
            revenue_account_id: Some(rev_acct),
            default_tax_rate_id: None,
        };
        let resolved = resolve_invoice_line_defaults(InvoiceLineOverrides::default(), Some(&sparse_service));
        assert_eq!(
            resolved,
            ResolvedInvoiceLineDefaults {
                unit_price: None,
                revenue_account_id: Some(rev_acct),
                tax_rate_id: None,
            }
        );

        // Without a service, line values pass through untouched.
        let line_tax = Uuid::from_u128(40);
        let resolved = resolve_invoice_line_defaults(
            InvoiceLineOverrides {
                unit_price: Some(Cents(5_000)),
                revenue_account_id: None,
                tax_rate_id: Some(line_tax),
            },
            None,
        );
        assert_eq!(
            resolved,
            ResolvedInvoiceLineDefaults {
                unit_price: Some(Cents(5_000)),
                revenue_account_id: None,
                tax_rate_id: Some(line_tax),
            }
        );
    }

    proptest! {
        #[test]
        fn resolve_invoice_line_defaults_line_always_wins_and_is_idempotent(
            line_price in prop::option::of(-1_000_000i64..1_000_000i64),
            line_rev in prop::option::of(1u128..100),
            line_tax in prop::option::of(1u128..100),
            svc_present in any::<bool>(),
            svc_price in prop::option::of(0i64..1_000_000i64),
            svc_rev in prop::option::of(101u128..200),
            svc_tax in prop::option::of(101u128..200),
        ) {
            let line = InvoiceLineOverrides {
                unit_price: line_price.map(Cents),
                revenue_account_id: line_rev.map(Uuid::from_u128),
                tax_rate_id: line_tax.map(Uuid::from_u128),
            };
            let svc = ServiceLineDefaults {
                default_unit_price: svc_price.map(Cents),
                revenue_account_id: svc_rev.map(Uuid::from_u128),
                default_tax_rate_id: svc_tax.map(Uuid::from_u128),
            };
            let svc_opt = svc_present.then_some(&svc);

            let once = resolve_invoice_line_defaults(line, svc_opt);

            // Explicit line values are never overwritten.
            if line.unit_price.is_some() {
                prop_assert_eq!(once.unit_price, line.unit_price);
            } else {
                prop_assert_eq!(once.unit_price, svc_opt.and_then(|s| s.default_unit_price));
            }
            if line.revenue_account_id.is_some() {
                prop_assert_eq!(once.revenue_account_id, line.revenue_account_id);
            } else {
                prop_assert_eq!(once.revenue_account_id, svc_opt.and_then(|s| s.revenue_account_id));
            }
            if line.tax_rate_id.is_some() {
                prop_assert_eq!(once.tax_rate_id, line.tax_rate_id);
            } else {
                prop_assert_eq!(once.tax_rate_id, svc_opt.and_then(|s| s.default_tax_rate_id));
            }

            // Re-applying defaults to an already-resolved line is idempotent.
            let twice = resolve_invoice_line_defaults(
                InvoiceLineOverrides {
                    unit_price: once.unit_price,
                    revenue_account_id: once.revenue_account_id,
                    tax_rate_id: once.tax_rate_id,
                },
                svc_opt,
            );
            prop_assert_eq!(once, twice);
        }
    }
}
