//! Shared wire protocol between `injector.exe` and `payload.dll`.
//!
//! The payload hosts a line-oriented named pipe; the injector connects, writes
//! one command line and reads one response terminated by [`RESPONSE_END`].

/// Prefix of the per-process named pipe path.
pub const PIPE_PREFIX: &str = r"\\.\pipe\pukey_trainer_";

/// Terminator appended to every response so the client can stop reading.
pub const RESPONSE_END: &str = "##END##";

/// Alcohol value written to the opponent so it busts (int32, internal units).
pub const WIN_ENEMY_ALCOHOL: i32 = 999;

/// Alcohol value written to the player so it can never lose first.
pub const WIN_PLAYER_ALCOHOL: i32 = 0;

/// Full pipe path for one game process.
pub fn pipe_name(pid: u32) -> String {
    format!("{}{}", PIPE_PREFIX, pid)
}

/// Command verbs understood by the payload dispatcher.
pub mod cmd {
    pub const PING: &str = "ping";
    pub const INFO: &str = "info";
    pub const DUMP: &str = "dump";
    pub const CLASSES: &str = "classes";
    pub const INST: &str = "inst";
    pub const FUNCS: &str = "funcs";
    pub const READ: &str = "read";
    pub const WRITE: &str = "write";
    pub const WIN: &str = "win";
    pub const FREEZE_PLAYER: &str = "freezep 0";
    pub const UNFREEZE_ALL: &str = "unfreeze 0";
    pub const LOCKS: &str = "locks";
    pub const QUIT: &str = "quit";
    pub const PROPS: &str = "props";
}
