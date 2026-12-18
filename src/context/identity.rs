//! Typed outer references never become arbitrary filesystem paths.

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum ObjectRef {
    Message(String),
    SessionMessage {
        session_id: String,
        message_ref: String,
    },
    TaskDelivery(String),
    TaskEvent {
        task_id: String,
        sequence: usize,
    },
    Memory {
        project_id: Option<String>,
        id: String,
    },
    /// One wiki page of the current version (`wiki/<slug>`), in global
    /// or in the named project.
    MemoryWiki {
        project_id: Option<String>,
        slug: String,
    },
    ProjectTask {
        project_id: String,
        task: Box<ObjectRef>,
    },
    LegacyMemory(String),
    UserEdit(String),
}
impl ObjectRef {
    pub(crate) fn parse(value: &str) -> Result<Self, String> {
        fn uuid(value: &str) -> Result<String, String> {
            let id = uuid::Uuid::parse_str(value)
                .map_err(|_| "InvalidArguments: complete UUID required")?;
            if id.to_string() != value {
                return Err("InvalidArguments: canonical complete UUID required".into());
            }
            Ok(value.into())
        }
        if let Some(id) = value.strip_prefix("global:") {
            if let Some(slug) = id.strip_prefix("wiki/") {
                validate_wiki_slug(slug)?;
                return Ok(Self::MemoryWiki {
                    project_id: None,
                    slug: slug.into(),
                });
            }
            validate_memory_id(id)?;
            return Ok(Self::Memory {
                project_id: None,
                id: id.into(),
            });
        }
        if let Some((project_id, object)) = value
            .strip_prefix("project:")
            .and_then(|v| v.split_once(':'))
        {
            if project_id.is_empty()
                || !project_id
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
            {
                return Err("InvalidArguments: invalid project identity".into());
            }
            if object.starts_with('t') {
                let task = Self::parse(object)?;
                if !matches!(task, Self::TaskDelivery(_) | Self::TaskEvent { .. }) {
                    return Err("InvalidArguments: expected task reference".into());
                }
                return Ok(Self::ProjectTask {
                    project_id: project_id.into(),
                    task: Box::new(task),
                });
            }
            if let Some(slug) = object.strip_prefix("wiki/") {
                validate_wiki_slug(slug)?;
                return Ok(Self::MemoryWiki {
                    project_id: Some(project_id.into()),
                    slug: slug.into(),
                });
            }
            validate_memory_id(object)?;
            return Ok(Self::Memory {
                project_id: Some(project_id.into()),
                id: object.into(),
            });
        }
        if value.starts_with('m') {
            // The detailed message-ref error echoes its input, and the
            // input here is unvalidated model text that may carry a
            // secret: the parse boundary reports the static shape
            // violation, the value itself stays with the caller.
            super::refs::MessageRef::parse(value)
                .map_err(|_| "InvalidArguments: invalid message reference".to_owned())?;
            return Ok(Self::Message(value.into()));
        }
        if let Some(value) = value.strip_prefix("user_edit/") {
            return Ok(Self::UserEdit(uuid(value)?));
        }
        if let Some(value) = value.strip_prefix('k') {
            return Ok(Self::LegacyMemory(uuid(value)?));
        }
        if let Some((session, message)) = value.strip_prefix('s').and_then(|v| v.split_once('/')) {
            super::refs::MessageRef::parse(message)
                .map_err(|_| "InvalidArguments: invalid message reference".to_owned())?;
            return Ok(Self::SessionMessage {
                session_id: uuid(session)?,
                message_ref: message.into(),
            });
        }
        if let Some((task, part)) = value.strip_prefix('t').and_then(|v| v.split_once('/')) {
            if task.is_empty()
                || task.len() > 64
                || !task.bytes().all(|byte| {
                    byte.is_ascii_lowercase()
                        || byte.is_ascii_digit()
                        || matches!(byte, b'-' | b'_')
                })
            {
                return Err("InvalidArguments: canonical task ID required".into());
            }
            if part == "delivery" {
                return Ok(Self::TaskDelivery(task.into()));
            }
            if let Some(sequence) = part.strip_prefix("events#") {
                let parsed = sequence
                    .parse::<usize>()
                    .map_err(|_| "InvalidArguments: event number")?;
                if parsed == 0 || parsed.to_string() != sequence {
                    return Err("InvalidArguments: canonical positive event number required".into());
                }
                return Ok(Self::TaskEvent {
                    task_id: task.into(),
                    sequence: parsed,
                });
            }
        }
        Err("InvalidArguments: unsupported or malformed source reference".into())
    }
}

fn validate_memory_id(id: &str) -> Result<(), String> {
    if id.len() < 5
        || !matches!(id.as_bytes()[0], b'n' | b'f' | b'p' | b'u' | b'e' | b'q')
        || !id[1..].bytes().all(|b| b.is_ascii_digit())
        || id[1..].parse::<u64>().ok().is_none_or(|n| n == 0)
    {
        return Err("InvalidArguments: invalid memory ID".into());
    }
    Ok(())
}

fn validate_wiki_slug(slug: &str) -> Result<(), String> {
    if crate::memory::valid_wiki_slug(slug) {
        return Ok(());
    }
    Err("InvalidArguments: invalid wiki page slug".into())
}
