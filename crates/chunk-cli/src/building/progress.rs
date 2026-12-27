use std::{sync::Arc, time::Duration};

#[derive(Clone, Copy)]
pub(crate) enum Phase {
    /// The first build downloads the compiler for backend code.
    Toolchain,
    Compile,
    /// The first build of a Blood app fetches bloodyhell and generates its code.
    Bloodyhell,
    Blood,
    Release,
}

impl Phase {
    pub fn name(self) -> &'static str {
        match self {
            Self::Toolchain => "Toolchain",
            Self::Compile => "Compile",
            Self::Bloodyhell => "bloodyhell",
            Self::Blood => "Blood",
            Self::Release => "Release",
        }
    }

    pub fn detail(self) -> &'static str {
        match self {
            Self::Toolchain => "Downloading scriptc, which compiles backend code to WebAssembly (about 220 MB, once)",
            Self::Compile => "Backend and JVM apps",
            Self::Bloodyhell => {
                "Downloading and running Mojang's Minecraft server to generate bloodyhell's data (once). By going on \
                 you accept the Minecraft EULA: https://www.minecraft.net/en-us/eula"
            }
            Self::Blood => "Blood apps",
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

    /// Only says what a first build downloads, which takes a while and may have terms.
    pub fn downloads() -> Self {
        Self::new(|event| {
            if let Event::Started(phase @ (Phase::Toolchain | Phase::Bloodyhell)) = event {
                let _ = cliclack::log::step(phase.detail());
            }
        })
    }

    pub fn emit(&self, event: Event) {
        if let Some(observer) = &self.0 {
            observer(event);
        }
    }
}
