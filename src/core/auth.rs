//! Principal authentication and authorization guards.
use crate::{
    domain::{Result, ServiceError},
    rpc::pb,
};
use std::collections::HashSet;

#[derive(Debug, Clone)]
pub enum CallerIdentity {
    /// Local IPC (Unix Domain Socket / Named Pipe) or embedded FFI: full owner privileges.
    LocalOwner,
    /// Authenticated network principal with explicit scopes.
    Principal(pb::Principal),
}

impl CallerIdentity {
    pub fn is_local_owner(&self) -> bool {
        matches!(self, Self::LocalOwner)
    }

    pub fn require_local_owner(&self, action: &str) -> Result<()> {
        if self.is_local_owner() {
            Ok(())
        } else {
            Err(ServiceError::permission_denied(format!(
                "{action} is restricted to local IPC (LOCAL_OWNER)"
            )))
        }
    }

    pub fn is_admin(&self) -> bool {
        match self {
            Self::LocalOwner => true,
            Self::Principal(p) => p.scopes.as_ref().is_some_and(|s| s.allow_admin),
        }
    }

    pub fn require_admin(&self, action: &str) -> Result<()> {
        if self.is_admin() {
            Ok(())
        } else {
            Err(ServiceError::permission_denied(format!(
                "{action} requires admin scope"
            )))
        }
    }

    pub fn require_channel_or_admin(&self, action: &str) -> Result<()> {
        match self {
            Self::LocalOwner => Ok(()),
            Self::Principal(p) => {
                if p.scopes.as_ref().is_some_and(|s| s.allow_admin)
                    || p.kind == pb::PrincipalKind::ChannelAdapter as i32
                {
                    Ok(())
                } else {
                    Err(ServiceError::permission_denied(format!(
                        "{action} requires admin or channel_adapter scope"
                    )))
                }
            }
        }
    }

    pub fn require_artifact_scope(&self, scope: &str, action: &str) -> Result<()> {
        if self.is_admin() {
            return Ok(());
        }
        if scope.starts_with("ws_") {
            return self.require_workspace_access(scope);
        }
        Err(ServiceError::permission_denied(format!(
            "{action} requires admin scope for non-workspace artifact scope '{scope}'"
        )))
    }

    pub fn require_approvals(&self) -> Result<()> {
        match self {
            Self::LocalOwner => Ok(()),
            Self::Principal(p) => {
                if p.scopes
                    .as_ref()
                    .is_some_and(|s| s.allow_approvals || s.allow_admin)
                {
                    Ok(())
                } else {
                    Err(ServiceError::permission_denied(
                        "principal does not have approval permission",
                    ))
                }
            }
        }
    }

    pub fn require_workspace_access(&self, workspace_id: &str) -> Result<()> {
        match self {
            Self::LocalOwner => Ok(()),
            Self::Principal(p) => {
                let Some(scopes) = p.scopes.as_ref() else {
                    return Err(ServiceError::permission_denied("principal has no scopes"));
                };
                if scopes.allow_all_workspaces
                    || scopes.allow_admin
                    || scopes.workspace_ids.iter().any(|id| id == workspace_id)
                {
                    Ok(())
                } else {
                    Err(ServiceError::permission_denied(format!(
                        "principal is not authorized for workspace {workspace_id}"
                    )))
                }
            }
        }
    }

    pub fn allowed_workspace_set(&self) -> Option<HashSet<String>> {
        match self {
            Self::LocalOwner => None,
            Self::Principal(p) => {
                let Some(scopes) = p.scopes.as_ref() else {
                    return Some(HashSet::new());
                };
                if scopes.allow_all_workspaces || scopes.allow_admin {
                    None
                } else {
                    Some(scopes.workspace_ids.iter().cloned().collect())
                }
            }
        }
    }
}
