//! Only closed categories can cross into diagnostics. Display retains the
//! original user guidance, but is never used to generate a diagnostic tag.
use crate::core_signer::ExitOutcome;
use std::{fmt, io};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Stage {
    Prefix,
    RunnerSpawn,
    ServiceStart,
    ServiceExit(ExitOutcome),
    SocketMetadata,
    SocketConnect,
    ComponentRequest,
    ComponentHttp(u16),
    ComponentTimeout,
    SocialLimited,
    SocialDenied,
    SocialTimeout,
    SocialRejected,
    SocialDisconnect,
    SocialFrame,
    SocialSequence,
    Finalize(crate::core_install_state::FinalizationFailure),
}

#[derive(Debug)]
pub(crate) struct Context {
    pub stage: Stage,
    source: io::Error,
    os: Option<i32>,
}
impl fmt::Display for Context {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result { self.source.fmt(f) }
}
impl std::error::Error for Context {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> { Some(&self.source) }
}
impl Stage {
    pub fn wrap(self, error: io::Error) -> io::Error {
        let os = error.raw_os_error();
        self.with_os(error, os)
    }
    pub fn with_os(self, error: io::Error, os: Option<i32>) -> io::Error {
        if Context::from_error(&error).is_some() { return error; }
        io::Error::new(error.kind(), Context { stage: self, source: error, os })
    }
    fn tag(self) -> &'static str {
        match self {
            Self::Prefix => "prefix.prepare",
            Self::RunnerSpawn => "runner.spawn",
            Self::ServiceStart => "service.start",
            Self::ServiceExit(ExitOutcome::Zero) => "service.ready exit=zero",
            Self::ServiceExit(ExitOutcome::NonZero) => "service.ready exit=nonzero",
            Self::ServiceExit(ExitOutcome::Unknown) => "service.ready exit=unknown",
            Self::ServiceExit(ExitOutcome::Signal) => "service.ready exit=signal",
            Self::SocketMetadata => "service.ready timeout last=socket-metadata",
            Self::SocketConnect => "service.ready timeout last=socket-connect",
            Self::ComponentRequest | Self::ComponentHttp(_) => "component.fetch",
            Self::ComponentTimeout => "component.fetch timeout",
            Self::SocialLimited => "social.rate-limited http=429",
            Self::SocialDenied => "social.permission-denied",
            Self::SocialTimeout => "social.timeout",
            Self::SocialRejected => "social.unavailable",
            Self::SocialDisconnect => "social.ipc-disconnected",
            Self::SocialFrame => "social.ipc-frame",
            Self::SocialSequence => "social.ipc-sequence",
            Self::Finalize(stage) => stage.tag(),
        }
    }
}
impl Context {
    pub fn from_error(error: &io::Error) -> Option<&Self> { error.get_ref()?.downcast_ref() }
    pub fn os(&self) -> Option<i32> { self.os }
    pub fn detail(&self) -> String {
        let stage = self.stage.tag();
        if let Stage::ComponentHttp(code @ 100..=599) = self.stage {
            return format!("stage={stage} http={code}");
        }
        match self.os.and_then(os_tag) {
            Some(os) => format!("stage={stage} os={os}"),
            None => format!("stage={stage}"),
        }
    }
}
pub fn os_tag(code: i32) -> Option<&'static str> {
    use nix::libc::*;
    Some(match code {
        EACCES => "EACCES", EPERM => "EPERM", ENOSPC => "ENOSPC", EDQUOT => "EDQUOT",
        EROFS => "EROFS", ENOENT => "ENOENT", EIO => "EIO", ECONNREFUSED => "ECONNREFUSED",
        ETIMEDOUT => "ETIMEDOUT", ENOTDIR => "ENOTDIR", EXDEV => "EXDEV",
        _ => return None,
    })
}
