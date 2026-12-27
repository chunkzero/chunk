use std::{sync::Arc, time::Duration};

#[derive(Clone, Copy)]
pub(crate) enum Phase {
    /// The first build downloads the compiler for backend code.
    Toolchain,
    Compile,
    /// Blood apps, whose first build also fetches bloodyhell.
    Blood,
    Release,
}

impl Phase {
    pub fn name(self) -> &'static str {
        match self {
            Self::Toolchain => "Toolchain",
            Self::Compile => "Compile",
            Self::Blood => "Blood",
            Self::Release => "Release",
        }
    }

    pub fn detail(self) -> &'static str {
        match self {
            Self::Toolchain => "Downloading scriptc, which compiles backend code to WebAssembly (about 220 MB, once)",
            Self::Compile => "Backend and JVM apps",
            Self::Blood => "Blood apps, and bloodyhell for them the first time",
            Self::Release => "Packaging release",
        }
    }
}

pub(crate) enum Event {
    Started(Phase),
    Finished(Phase, Duration),
    Output(String),
}

/// Optional observer shared by the build and its output readers.
#[derive(Clone, Default)]
pub(crate) struct Progress(Option<Arc<dyn Fn(Event) + Send + Sync>>);

impl Progress {
    pub fn new(observer: impl Fn(Event) + Send + Sync + 'static) -> Self {
        Self(Some(Arc::new(observer)))
    }

    pub fn emit(&self, event: Event) {
        if let Some(observer) = &self.0 {
            observer(event);
        }
    }
}
