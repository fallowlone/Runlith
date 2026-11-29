//! Minimal Project domain entity: identity plus name only.
//!
//! No organization, cloud, team, billing, or account semantics — those are
//! not required by G2.

use crate::error::{DomainError, DomainResult};
use crate::id::ProjectId;

/// Upper bound in bytes on one Project name at admission (see
/// [`crate::MAX_TASK_OBJECTIVE_BYTES`] for why stored text is bounded).
pub const MAX_PROJECT_NAME_BYTES: usize = 4096;

/// A durable unit of work ownership grouping related tasks.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Project {
    id: ProjectId,
    name: String,
}

impl Project {
    /// Creates a project with a validated id and non-blank name.
    pub fn new(id: ProjectId, name: impl Into<String>) -> DomainResult<Self> {
        let name = name.into();
        if name.trim().is_empty() {
            return Err(DomainError::input("project name must not be blank"));
        }
        Ok(Self {
            id,
            name: name.trim().to_owned(),
        })
    }

    /// Admission check for a Project about to be persisted: the name must
    /// stay within [`MAX_PROJECT_NAME_BYTES`]. Separate from [`Project::new`]
    /// so stored rows keep loading.
    pub fn ensure_admissible_size(&self) -> DomainResult<()> {
        if self.name.len() > MAX_PROJECT_NAME_BYTES {
            return Err(DomainError::input(format!(
                "project name exceeds {MAX_PROJECT_NAME_BYTES} bytes"
            )));
        }
        Ok(())
    }

    /// Project identity.
    #[must_use]
    pub fn id(&self) -> &ProjectId {
        &self.id
    }

    /// Human-readable project name.
    #[must_use]
    pub fn name(&self) -> &str {
        &self.name
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn admission_limits_the_name_but_new_still_restores_larger_stored_rows() {
        let id = ProjectId::new("P-1").unwrap();
        let at_limit = Project::new(id.clone(), "n".repeat(MAX_PROJECT_NAME_BYTES)).unwrap();
        assert!(at_limit.ensure_admissible_size().is_ok());
        let over = Project::new(id, "n".repeat(MAX_PROJECT_NAME_BYTES + 1)).unwrap();
        assert!(matches!(
            over.ensure_admissible_size(),
            Err(DomainError::InvalidInput(_))
        ));
    }

    #[test]
    fn project_holds_id_and_name() {
        let project = Project::new(ProjectId::new("P-1").unwrap(), "Runlith").unwrap();
        assert_eq!(project.id().as_str(), "P-1");
        assert_eq!(project.name(), "Runlith");
    }

    #[test]
    fn project_rejects_blank_name() {
        let id = ProjectId::new("P-1").unwrap();
        assert!(Project::new(id.clone(), "").is_err());
        assert!(Project::new(id, "   ").is_err());
    }
}
