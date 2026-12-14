//! Generic-password items in the bridge user's macOS Keychain. The journal
//! keeps only a reference. Each write uses a fresh account until SQLite commits.
use crate::history::StoreError;
use ring::digest;
use std::{fmt::Write, os::unix::ffi::OsStrExt, path::Path};
#[cfg(target_os = "macos")]
use std::{ffi::c_void, ptr};
#[cfg(test)]
use std::{collections::HashMap, sync::{Arc, Mutex}};

pub(super) const LEGACY_MARKER: &[u8] = b"mac-keychain/v1";
pub(super) const MARKER: &[u8] = b"mac-keychain/v2";

#[cfg(target_os = "macos")]
#[link(name = "Security", kind = "framework")]
unsafe extern "C" {
    fn SecKeychainAddGenericPassword(
        keychain: *const c_void,
        service_len: u32,
        service: *const u8,
        account_len: u32,
        account: *const u8,
        password_len: u32,
        password: *const u8,
        item: *mut *mut c_void,
    ) -> i32;
    fn SecKeychainFindGenericPassword(
        keychain: *const c_void,
        service_len: u32,
        service: *const u8,
        account_len: u32,
        account: *const u8,
        password_len: *mut u32,
        password: *mut *mut c_void,
        item: *mut *mut c_void,
    ) -> i32;
    fn SecKeychainItemFreeContent(attributes: *const c_void, data: *mut c_void) -> i32;
    fn SecKeychainItemModifyAttributesAndData(
        item: *const c_void,
        attributes: *const c_void,
        len: u32,
        data: *const u8,
    ) -> i32;
    fn SecKeychainItemDelete(item: *const c_void) -> i32;
}

#[cfg(target_os = "macos")]
#[link(name = "CoreFoundation", kind = "framework")]
unsafe extern "C" {
    fn CFRelease(reference: *const c_void);
}

#[derive(Clone)]
pub(super) struct Keychain {
    service: String,
    #[cfg(test)]
    fixture: Option<Arc<Mutex<HashMap<String, String>>>>,
}

impl Keychain {
    pub(super) fn for_workspace(journal: &Path) -> Self {
        let directory = journal.parent().unwrap_or(journal);
        let canonical = directory
            .canonicalize()
            .unwrap_or_else(|_| directory.to_owned());
        let hash = digest::digest(&digest::SHA256, canonical.as_os_str().as_bytes());
        Self {
            service: format!("com.swarmhub.herdr.vault.{}", hex(hash.as_ref())),
            #[cfg(test)]
            fixture: Some(Arc::default()),
        }
    }

    // Keep signing material unreachable via journal-controlled secret accounts,
    // including legacy Keychain lookups and queued retirements.
    pub(super) fn grants(&self) -> Self {
        Self {
            service: format!("{}.grants", self.service),
            #[cfg(test)]
            fixture: self.fixture.clone(),
        }
    }

    pub(super) fn sessions(&self) -> Self {
        Self {
            service: format!("{}.sessions", self.service),
            #[cfg(test)]
            fixture: self.fixture.clone(),
        }
    }

    pub(super) fn service(&self) -> &str {
        &self.service
    }

    #[cfg(test)]
    pub(super) fn fixture(journal: &Path) -> Self {
        Self::for_workspace(journal)
    }

    pub(super) fn add(&self, id: &str, nonce: &[u8], value: &str) -> Result<String, StoreError> {
        let account = account(id, nonce);
        #[cfg(test)]
        if let Some(items) = &self.fixture {
            let mut items = items.lock().map_err(|_| StoreError)?;
            let slot = format!("{}/{}", self.service, account);
            if items.contains_key(&slot) {
                return Err(StoreError);
            }
            items.insert(slot, value.into());
            return Ok(account);
        }
        #[cfg(target_os = "macos")]
        return self.add_native(account, value.as_bytes());
        #[cfg(not(target_os = "macos"))]
        Err(StoreError)
    }

    #[cfg(target_os = "macos")]
    fn add_native(&self, account: String, value: &[u8]) -> Result<String, StoreError> {
        // Null keychain selects the current user's default keychain.
        let status = unsafe {
            SecKeychainAddGenericPassword(
                ptr::null(),
                self.service.len() as u32,
                self.service.as_ptr(),
                account.len() as u32,
                account.as_ptr(),
                value.len() as u32,
                value.as_ptr(),
                ptr::null_mut(),
            )
        };
        if status == 0 {
            Ok(account)
        } else {
            Err(StoreError)
        }
    }

    pub(super) fn read(&self, id: &str, nonce: &[u8]) -> Result<String, StoreError> {
        self.find(id, nonce)?.ok_or(StoreError)
    }

    pub(super) fn find(&self, id: &str, nonce: &[u8]) -> Result<Option<String>, StoreError> {
        let account = account(id, nonce);
        #[cfg(test)]
        if let Some(items) = &self.fixture {
            return Ok(items.lock().map_err(|_| StoreError)?.get(&format!("{}/{}", self.service, account)).cloned());
        }
        #[cfg(target_os = "macos")]
        return self.read_native(&account);
        #[cfg(not(target_os = "macos"))]
        Err(StoreError)
    }

    #[cfg(target_os = "macos")]
    fn read_native(&self, account: &str) -> Result<Option<String>, StoreError> {
        let mut len = 0;
        let mut data = ptr::null_mut();
        let status = unsafe {
            SecKeychainFindGenericPassword(
                ptr::null(),
                self.service.len() as u32,
                self.service.as_ptr(),
                account.len() as u32,
                account.as_ptr(),
                &mut len,
                &mut data,
                ptr::null_mut(),
            )
        };
        const ITEM_NOT_FOUND: i32 = -25300;
        if status == ITEM_NOT_FOUND {
            return Ok(None);
        }
        if status != 0 || data.is_null() {
            return Err(StoreError);
        }
        // Security.framework owns this allocation until SecKeychainItemFreeContent.
        unsafe {
            let bytes = std::slice::from_raw_parts(data.cast::<u8>(), len as usize);
            let decoded = std::str::from_utf8(bytes)
                .map(str::to_owned)
                .map_err(|_| StoreError);
            SecKeychainItemFreeContent(ptr::null(), data);
            decoded.map(Some)
        }
    }

    pub(super) fn replace(&self, account: &str, value: &str) -> Result<(), StoreError> {
        self.modify(account, Some(value))
    }

    pub(super) fn remove(&self, account: &str) -> Result<(), StoreError> {
        self.modify(account, None)
    }

    fn modify(&self, account: &str, value: Option<&str>) -> Result<(), StoreError> {
        #[cfg(test)]
        if let Some(items) = &self.fixture {
            let mut items = items.lock().map_err(|_| StoreError)?;
            let slot = format!("{}/{}", self.service, account);
            if let Some(value) = value {
                *items.get_mut(&slot).ok_or(StoreError)? = value.to_owned();
            } else {
                items.remove(&slot);
            }
            return Ok(());
        }
        #[cfg(target_os = "macos")]
        return self.modify_native(account, value);
        #[cfg(not(target_os = "macos"))]
        Err(StoreError)
    }

    #[cfg(target_os = "macos")]
    fn modify_native(&self, account: &str, value: Option<&str>) -> Result<(), StoreError> {
        let mut item = ptr::null_mut();
        unsafe {
            let status = SecKeychainFindGenericPassword(
                ptr::null(),
                self.service.len() as u32,
                self.service.as_ptr(),
                account.len() as u32,
                account.as_ptr(),
                ptr::null_mut(),
                ptr::null_mut(),
                &mut item,
            );
            const ITEM_NOT_FOUND: i32 = -25300;
            if status == ITEM_NOT_FOUND && value.is_none() {
                return Ok(());
            }
            if status != 0 || item.is_null() {
                return Err(StoreError);
            }
            let status = match value {
                Some(data) => SecKeychainItemModifyAttributesAndData(
                    item, ptr::null(), data.len() as u32, data.as_ptr(),
                ),
                None => SecKeychainItemDelete(item),
            };
            CFRelease(item);
            if status == 0 || (status == ITEM_NOT_FOUND && value.is_none()) {
                Ok(())
            } else {
                Err(StoreError)
            }
        }
    }
}

pub(super) fn account(id: &str, nonce: &[u8]) -> String {
    format!("{id}.{}", hex(nonce))
}

fn hex(bytes: &[u8]) -> String {
    let mut result = String::with_capacity(bytes.len() * 2);
    for byte in bytes {
        let _ = write!(result, "{byte:02x}");
    }
    result
}
