//! Windows file association helpers.
//!
//! Associations are written for the current user only (`HKEY_CURRENT_USER`),
//! so no administrator rights are needed. Windows protects the default app of
//! an extension once the user has chosen one; in that case Oculante can still
//! make itself available in the "Open with" menu and in the Default Apps
//! settings.

use anyhow::{Context, Result};
use std::os::windows::process::CommandExt;
use std::path::Path;
use std::process::Command;
use winreg::enums::{HKEY_CURRENT_USER, KEY_ALL_ACCESS, KEY_READ, KEY_WRITE};
use winreg::RegKey;

use crate::utils::SUPPORTED_EXTENSIONS;

/// ProgID that identifies Oculante for all supported image types.
const PROG_ID: &str = "Oculante.Image";
const FRIENDLY_NAME: &str = "Oculante image";
const FRIENDLY_APP_NAME: &str = "Oculante";
/// No console window when refreshing the shell.
const CREATE_NO_WINDOW: u32 = 0x0800_0000;

fn current_exe() -> Result<String> {
    Ok(std::env::current_exe()
        .context("Can't determine the path of the running executable")?
        .to_string_lossy()
        .to_string())
}

fn app_key_name(exe: &str) -> String {
    Path::new(exe)
        .file_name()
        .map(|name| name.to_string_lossy().to_string())
        .unwrap_or_else(|| "oculante.exe".to_string())
}

fn classes_key() -> Result<RegKey> {
    RegKey::predef(HKEY_CURRENT_USER)
        .open_subkey_with_flags("Software\\Classes", KEY_ALL_ACCESS)
        .context("Can't open HKEY_CURRENT_USER\\Software\\Classes")
}

fn command_for(exe: &str) -> String {
    format!("\"{exe}\" \"%1\"")
}

fn icon_for(exe: &str) -> String {
    format!("\"{exe}\",0")
}

/// Is Oculante registered as a handler for this executable?
pub fn is_registered() -> bool {
    let Ok(exe) = current_exe() else {
        return false;
    };
    let expected = command_for(&exe);
    let current = RegKey::predef(HKEY_CURRENT_USER)
        .open_subkey(format!(
            "Software\\Classes\\{PROG_ID}\\shell\\open\\command"
        ))
        .and_then(|key| key.get_value::<String, _>(""));
    match current {
        Ok(command) => command.eq_ignore_ascii_case(&expected),
        Err(_) => false,
    }
}

/// Register Oculante in the "Open with" menu for all supported image types.
///
/// This does not change which application is the default.
pub fn register() -> Result<()> {
    let exe = current_exe()?;
    let classes = classes_key()?;

    // The ProgID that the shell can open.
    let (prog_id, _) = classes.create_subkey(PROG_ID)?;
    prog_id.set_value("", &FRIENDLY_NAME)?;
    let (icon, _) = prog_id.create_subkey("DefaultIcon")?;
    icon.set_value("", &icon_for(&exe))?;
    let (command, _) = prog_id.create_subkey("shell\\open\\command")?;
    command.set_value("", &command_for(&exe))?;

    // Application entry, used by the "Open with" menu.
    let (application, _) =
        classes.create_subkey(format!("Applications\\{}", app_key_name(&exe)))?;
    application.set_value("FriendlyAppName", &FRIENDLY_APP_NAME)?;
    let (app_icon, _) = application.create_subkey("DefaultIcon")?;
    app_icon.set_value("", &icon_for(&exe))?;
    let (app_command, _) = application.create_subkey("shell\\open\\command")?;
    app_command.set_value("", &command_for(&exe))?;
    let (supported_types, _) = application.create_subkey("SupportedTypes")?;

    for extension in SUPPORTED_EXTENSIONS {
        let (extension_key, _) = classes.create_subkey(format!(".{extension}"))?;
        let (open_with, _) = extension_key.create_subkey("OpenWithProgids")?;
        open_with.set_value(PROG_ID, &"")?;
        supported_types.set_value(&format!(".{extension}"), &"")?;
    }

    // Capabilities make Oculante show up in Windows' "Default Apps" screen.
    let hkcu = RegKey::predef(HKEY_CURRENT_USER);
    let (capabilities, _) = hkcu.create_subkey("Software\\Oculante\\Capabilities")?;
    capabilities.set_value("ApplicationName", &FRIENDLY_APP_NAME)?;
    capabilities.set_value(
        "ApplicationDescription",
        &"A minimalistic image viewer with analysis and editing tools",
    )?;
    let (file_associations, _) = capabilities.create_subkey("FileAssociations")?;
    for extension in SUPPORTED_EXTENSIONS {
        file_associations.set_value(&format!(".{extension}"), &PROG_ID)?;
    }
    let (registered_apps, _) = hkcu.create_subkey("Software\\RegisteredApplications")?;
    registered_apps.set_value("Oculante", &"Software\\Oculante\\Capabilities")?;

    notify_shell();
    Ok(())
}

/// Register Oculante and try to make it the default handler for its formats.
///
/// Windows may ignore this for extensions where the user has already made a
/// choice. The Default Apps settings remain the reliable way to set it.
pub fn set_default() -> Result<()> {
    register()?;
    let classes = classes_key()?;
    for extension in SUPPORTED_EXTENSIONS {
        let (extension_key, _) = classes.create_subkey(format!(".{extension}"))?;
        extension_key.set_value("", &PROG_ID)?;
    }
    notify_shell();
    Ok(())
}

/// Remove the associations written by [`register`] and [`set_default`].
pub fn unregister() -> Result<()> {
    let classes = classes_key()?;
    let _ = classes.delete_subkey_all(PROG_ID);

    if let Ok(exe) = current_exe() {
        let _ = classes.delete_subkey_all(format!("Applications\\{}", app_key_name(&exe)));
    }

    for extension in SUPPORTED_EXTENSIONS {
        if let Ok(open_with) = classes.open_subkey_with_flags(
            format!(".{extension}\\OpenWithProgids"),
            KEY_READ | KEY_WRITE,
        ) {
            let _ = open_with.delete_value(PROG_ID);
        }
        if let Ok(extension_key) =
            classes.open_subkey_with_flags(format!(".{extension}"), KEY_READ | KEY_WRITE)
        {
            // Only clear the default when it points at us.
            if extension_key
                .get_value::<String, _>("")
                .map(|value| value.eq_ignore_ascii_case(PROG_ID))
                .unwrap_or(false)
            {
                let _ = extension_key.delete_value("");
            }
        }
    }

    let hkcu = RegKey::predef(HKEY_CURRENT_USER);
    if let Ok(registered_apps) =
        hkcu.open_subkey_with_flags("Software\\RegisteredApplications", KEY_READ | KEY_WRITE)
    {
        let _ = registered_apps.delete_value("Oculante");
    }
    let _ = hkcu.delete_subkey_all("Software\\Oculante");

    notify_shell();
    Ok(())
}

/// Ask Explorer to refresh icons and the "Open with" menu.
fn notify_shell() {
    let _ = Command::new("ie4uinit.exe")
        .arg("-show")
        .creation_flags(CREATE_NO_WINDOW)
        .spawn();
}
