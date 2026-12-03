//! Pure output compactors for structured formats, logs, stack traces, build
//! steps, dependency trees, CLI tools and cloud/Kubernetes output.

pub mod buildkit;
pub mod cli_views;
pub mod cloud_views;
pub mod csvview;
pub mod deptree;
pub mod floor;
pub mod jsonview;
pub mod logview;
pub mod stacktrace;
pub mod tableview;
