//! Starting the app when the user signs in, through the OS's own start-up list.

use std::io;

use auto_launch::{AutoLaunch, AutoLaunchBuilder};

#[derive(Debug, thiserror::Error)]
pub enum Error {
    #[error("can't find the app's own path: {0}")]
    Path(#[from] io::Error),
    #[error("can't change the start-up list: {0}")]
    Launch(#[from] auto_launch::Error),
}

fn entry() -> Result<AutoLaunch, Error> {
    let exe = std::env::current_exe()?;
    let mut builder = AutoLaunchBuilder::new();
    builder
        .set_app_name("STT Typer")
        .set_app_path(&exe.to_string_lossy());
    #[cfg(windows)]
    builder.set_windows_enable_mode(auto_launch::WindowsEnableMode::CurrentUser);
    Ok(builder.build()?)
}

/// Read from the OS each time, so a change made in Task Manager shows up.
pub fn is_enabled() -> Result<bool, Error> {
    Ok(entry()?.is_enabled()?)
}

pub fn set(on: bool) -> Result<(), Error> {
    let entry = entry()?;
    if on {
        entry.enable()?;
    } else {
        entry.disable()?;
    }
    Ok(())
}
