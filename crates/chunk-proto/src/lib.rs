//! Internal service bindings. Application code uses deployment-bound clients.

pub mod control {
    //! Control's system-table row encodings.
    #[allow(clippy::all, clippy::pedantic)]
    pub mod v1 {
        tonic::include_proto!("chunk.control.v1");
    }
}

pub mod runner {
    //! The function runner protocol between cores and shared runners.
    #[allow(clippy::all, clippy::pedantic)]
    pub mod v1 {
        tonic::include_proto!("chunk.runner.v1");
    }
}

pub mod sync {
    #[allow(clippy::all, clippy::pedantic)]
    pub mod v1 {
        tonic::include_proto!("chunk.sync.v1");
    }
}

pub mod minecraft {
    //! The Minecraft adapter's messages, which core carries without reading.

    /// The claim of a player's identity that holds their [`v1::Profile`].
    pub const PROFILE_CLAIM: &str = "minecraft:profile";

    #[allow(clippy::all, clippy::pedantic)]
    pub mod v1 {
        tonic::include_proto!("chunk.minecraft.v1");
    }
}
