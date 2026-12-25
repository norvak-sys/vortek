//! Fail-closed policy checks for RTDI-01.

use crate::contract::{PerceptionPolicy, UiElement};

/// Placeholder written instead of a password-control name.
pub const REDACTED: &str = "<redacted>";

/// Hard upper bounds accepted for a policy (protects against runaway UIA walks).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PolicyLimits {
    pub max_elements: u32,
    pub max_depth: u8,
}

impl Default for PolicyLimits {
    fn default() -> Self {
        Self {
            max_elements: 2000,
            max_depth: 24,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PolicyError {
    ZeroElements,
    ElementCap(u32),
    ZeroDepth,
    DepthCap(u8),
    PersistenceNotAllowed,
    PasswordRedactionRequired,
}

impl std::fmt::Display for PolicyError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            PolicyError::ZeroElements => write!(f, "max_elements must be at least 1"),
            PolicyError::ElementCap(cap) => write!(f, "max_elements exceeds hard cap of {cap}"),
            PolicyError::ZeroDepth => write!(f, "max_depth must be at least 1"),
            PolicyError::DepthCap(cap) => write!(f, "max_depth exceeds hard cap of {cap}"),
            PolicyError::PersistenceNotAllowed => {
                write!(f, "persist_frames is not allowed in RTDI-01")
            }
            PolicyError::PasswordRedactionRequired => {
                write!(f, "redact_passwords must stay enabled")
            }
        }
    }
}

impl std::error::Error for PolicyError {}

/// Validate a policy against the built-in hard limits. No silent clamping.
pub fn validate(policy: &PerceptionPolicy, limits: &PolicyLimits) -> Result<(), PolicyError> {
    if policy.max_elements == 0 {
        return Err(PolicyError::ZeroElements);
    }
    if policy.max_elements > limits.max_elements {
        return Err(PolicyError::ElementCap(limits.max_elements));
    }
    if policy.max_depth == 0 {
        return Err(PolicyError::ZeroDepth);
    }
    if policy.max_depth > limits.max_depth {
        return Err(PolicyError::DepthCap(limits.max_depth));
    }
    if policy.capture.persist_frames {
        return Err(PolicyError::PersistenceNotAllowed);
    }
    if !policy.redact_passwords {
        return Err(PolicyError::PasswordRedactionRequired);
    }
    Ok(())
}

/// Apply redaction to a single element. Password controls never expose their name.
pub fn sanitize_element(element: &mut UiElement) {
    if element.is_password {
        element.name = REDACTED.to_string();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn policy() -> PerceptionPolicy {
        PerceptionPolicy::default()
    }

    #[test]
    fn default_policy_is_valid_and_capture_is_off() {
        let p = policy();
        assert!(!p.capture.enabled);
        assert!(!p.capture.persist_frames);
        assert!(validate(&p, &PolicyLimits::default()).is_ok());
    }

    #[test]
    fn rejects_zero_or_excessive_limits() {
        let mut p = policy();
        p.max_elements = 0;
        assert_eq!(
            validate(&p, &PolicyLimits::default()),
            Err(PolicyError::ZeroElements)
        );
        p.max_elements = 2001;
        assert_eq!(
            validate(&p, &PolicyLimits::default()),
            Err(PolicyError::ElementCap(2000))
        );
        let mut p = policy();
        p.max_depth = 0;
        assert_eq!(
            validate(&p, &PolicyLimits::default()),
            Err(PolicyError::ZeroDepth)
        );
        p.max_depth = 25;
        assert_eq!(
            validate(&p, &PolicyLimits::default()),
            Err(PolicyError::DepthCap(24))
        );
    }

    #[test]
    fn rejects_persistence_and_disabled_redaction() {
        let mut p = policy();
        p.capture.persist_frames = true;
        assert_eq!(
            validate(&p, &PolicyLimits::default()),
            Err(PolicyError::PersistenceNotAllowed)
        );
        let mut p = policy();
        p.redact_passwords = false;
        assert_eq!(
            validate(&p, &PolicyLimits::default()),
            Err(PolicyError::PasswordRedactionRequired)
        );
    }

    #[test]
    fn sanitize_masks_only_password_names() {
        let mut password = UiElement {
            index: 0,
            depth: 1,
            control_type: 50004,
            role: "Edit".into(),
            name: "Geheimes Passwort".into(),
            automation_id: Some("pw".into()),
            class_name: None,
            bounds: None,
            enabled: true,
            offscreen: false,
            is_password: true,
            runtime_id: None,
            has_focus: false,
        };
        sanitize_element(&mut password);
        assert_eq!(password.name, REDACTED);

        let mut normal = password.clone();
        normal.is_password = false;
        normal.name = "Benutzername".into();
        sanitize_element(&mut normal);
        assert_eq!(normal.name, "Benutzername");
    }
}
