//! Process Control service client for iOS instruments protocol.
//!
//! This module provides a client for interacting with the process control service
//! on iOS devices through the instruments protocol. It allows launching, killing,
//! and managing processes on the device.
//!
//! # Example
//! ```rust,no_run
//! #[tokio::main]
//! async fn main() -> Result<(), IdeviceError> {
//!     // Create base client (implementation specific)
//!     let mut client = RemoteServerClient::new(your_transport);
//!
//!     // Create process control client
//!     let mut process_control = ProcessControlClient::new(&mut client).await?;
//!
//!     // Launch an app
//!     let pid = process_control.launch_app(
//!         "com.example.app",
//!         None,       // Environment variables
//!         None,       // Arguments
//!         false,      // Start suspended
//!         true        // Kill existing
//!     ).await?;
//!     println!("Launched app with PID: {}", pid);
//!
//!     // Disable memory limits
//!     process_control.disable_memory_limit(pid).await?;
//!
//!     // Kill the app
//!     process_control.kill_app(pid).await?;
//!
//!     Ok(())
//! }
//! ```

use plist::{Dictionary, Value};
use tracing::warn;

use super::errors::DvtError;
use crate::{IdeviceError, ReadWrite, dvt::message::AuxValue, obf};

use super::remote_server::{Channel, RemoteServerClient};

/// Client for process control operations on iOS devices
///
/// Provides methods for launching, killing, and managing processes through the
/// instruments protocol. Each instance maintains its own communication channel.
#[derive(Debug)]
pub struct ProcessControlClient<'a, R: ReadWrite> {
    /// The underlying channel for communication
    channel: Channel<'a, R>,
}

fn parse_u64_value(value: &Value) -> Option<u64> {
    match value {
        Value::Integer(v) => v.as_unsigned(),
        Value::String(s) => s.parse().ok(),
        _ => None,
    }
}

/// What an archived `NSError` says went wrong: the failure reason, or the description, of the innermost of the
/// errors under it that has one. The outer ones only say that the request failed. `None` if `archive` is not an
/// `NSError`'s.
///
/// Read from the archive itself, as `ns_keyed_archive` has no `NSError` and decodes one to text without its strings.
fn ns_error_reason(archive: &[u8]) -> Option<String> {
    let archive: Value = plist::from_bytes(archive).ok()?;
    let archive = archive.as_dictionary()?;
    let objects = archive.get("$objects")?.as_array()?;
    let follow = |value: &Value| objects.get(value.as_uid()?.get() as usize);

    let mut reason = None;
    let mut error = follow(archive.get("$top")?.as_dictionary()?.get("root")?)?;
    // An error underlies another at most a few times over; an archive may say otherwise.
    for _ in 0..8 {
        let fields = error.as_dictionary()?;
        let class = follow(fields.get("$class")?)?.as_dictionary()?;
        if class.get("$classname")?.as_string()? != "NSError" {
            return None;
        }
        let info = follow(fields.get("NSUserInfo")?)?.as_dictionary()?;
        let keys = info.get("NS.keys")?.as_array()?;
        let values = info.get("NS.objects")?.as_array()?;
        let said = |name: &str| {
            keys.iter()
                .zip(values)
                .find(|(key, _)| follow(key).and_then(Value::as_string) == Some(name))
                .and_then(|(_, value)| follow(value))
        };
        reason = said("NSLocalizedFailureReason")
            .or_else(|| said("NSLocalizedDescription"))
            .and_then(Value::as_string)
            .or(reason);
        match said("NSUnderlyingError") {
            Some(underlying) => error = underlying,
            None => break,
        }
    }
    reason.map(ToOwned::to_owned)
}

/// The PID a launch was answered with, or the reason the device gave for refusing it.
fn launched_pid(answer: Option<&Value>, archive: Option<&[u8]>) -> Result<u64, IdeviceError> {
    if let Some(pid) = answer.and_then(parse_u64_value) {
        return Ok(pid);
    }
    if let Some(reason) = archive.and_then(ns_error_reason) {
        warn!("Launch failed: {reason}");
        return Err(IdeviceError::InternalError(reason));
    }
    warn!("PID wasn't parseable: {answer:?}");
    Err(IdeviceError::UnexpectedResponse(
        "expected integer PID in launch app response".into(),
    ))
}

impl<'a, R: ReadWrite> ProcessControlClient<'a, R> {
    /// Creates a new ProcessControlClient
    ///
    /// # Arguments
    /// * `client` - The base RemoteServerClient to use
    ///
    /// # Returns
    /// * `Ok(ProcessControlClient)` - Connected client instance
    /// * `Err(IdeviceError)` - If channel creation fails
    ///
    /// # Errors
    /// * Propagates errors from channel creation
    pub async fn new(client: &'a mut RemoteServerClient<R>) -> Result<Self, IdeviceError> {
        let channel = client
            .make_channel(obf!("com.apple.instruments.server.services.processcontrol"))
            .await?; // Drop `&mut client` before continuing

        Ok(Self { channel })
    }

    /// Launches an application on the device
    ///
    /// # Arguments
    /// * `bundle_id` - The bundle identifier of the app to launch
    /// * `env_vars` - Optional environment variables dictionary
    /// * `arguments` - Optional launch arguments dictionary
    /// * `start_suspended` - Whether to start the process suspended
    /// * `kill_existing` - Whether to kill existing instances of the app
    ///
    /// # Returns
    /// * `Ok(u64)` - PID of the launched process
    /// * `Err(IdeviceError)` - If launch fails
    ///
    /// # Errors
    /// * `IdeviceError::InternalError` with the device's own reason if it refuses to launch the app
    /// * `IdeviceError::UnexpectedResponse` if the response is neither a PID nor an error
    /// * Other communication or serialization errors
    pub async fn launch_app(
        &mut self,
        bundle_id: impl Into<String>,
        env_vars: Option<Dictionary>,
        arguments: Option<Dictionary>,
        start_suspended: bool,
        kill_existing: bool,
    ) -> Result<u64, IdeviceError> {
        let options = crate::plist!(dict {
           "StartSuspendedKey": start_suspended,
            "KillExisting": kill_existing
        });
        self.launch_with_options(
            bundle_id,
            env_vars.unwrap_or_default(),
            arguments
                .unwrap_or_default()
                .into_iter()
                .map(|(_, value)| value)
                .collect(),
            options,
        )
        .await
    }

    /// Launches a process with fully customisable options.
    ///
    /// This is a lower-level variant of [`launch_app`](Self::launch_app) that
    /// accepts a pre-built `args` array (`Vec<plist::Value>`) and a custom
    /// `options` dictionary (e.g. `{"StartSuspendedKey": false, "ActivateSuspended": true}`).
    ///
    /// # Arguments
    /// * `bundle_id`  - Bundle identifier of the app to launch
    /// * `env`        - Environment variables
    /// * `args`       - Launch arguments (each element already a `plist::Value::String`)
    /// * `options`    - Launch options dictionary
    ///
    /// # Returns
    /// * `Ok(u64)` - PID of the launched process
    pub(crate) async fn launch_with_options(
        &mut self,
        bundle_id: impl Into<String>,
        env: Dictionary,
        args: Vec<Value>,
        options: Dictionary,
    ) -> Result<u64, IdeviceError> {
        let res = self
            .channel
            .call_method_with_reply(
                Some(Value::String(
                    "launchSuspendedProcessWithDevicePath:bundleIdentifier:environment:arguments:options:"
                        .into(),
                )),
                Some(vec![
                    AuxValue::archived_value(Value::String(String::new())), // device_path = ""
                    AuxValue::archived_value(bundle_id.into()),
                    AuxValue::archived_value(Value::Dictionary(env)),
                    AuxValue::archived_value(Value::Array(args)),
                    AuxValue::archived_value(Value::Dictionary(options)),
                ]),
            )
            .await?;
        launched_pid(res.data.as_ref(), res.raw_data.as_deref())
    }

    /// Kills a running process
    ///
    /// # Arguments
    /// * `pid` - Process ID to kill
    ///
    /// # Returns
    /// * `Ok(())` - Once the device has taken the request
    /// * `Err(IdeviceError)` - If the device refuses it, or communication fails
    ///
    /// # Note
    /// The process may still be there for a moment after the device has answered.
    pub async fn kill_app(&mut self, pid: u64) -> Result<(), IdeviceError> {
        // The PID goes as an object: given as a plain number, the device closes the connection and kills nothing.
        let answer = self
            .channel
            .call_method_with_reply(
                "killPid:".into(),
                Some(vec![AuxValue::archived_value(Value::Integer(pid.into()))]),
            )
            .await?;

        match answer.raw_data.as_deref().and_then(ns_error_reason) {
            Some(reason) => Err(IdeviceError::InternalError(reason)),
            None => Ok(()),
        }
    }

    /// Disables memory limits for a process
    ///
    /// # Arguments
    /// * `pid` - Process ID to modify
    ///
    /// # Returns
    /// * `Ok(())` - If memory limits were disabled
    /// * `Err(IdeviceError)` - If operation fails
    ///
    /// # Errors
    /// * `IdeviceError::DisableMemoryLimitFailed` if device reports failure
    /// * `IdeviceError::UnexpectedResponse("unexpected response".into())` for invalid responses
    /// * Other communication errors
    pub async fn disable_memory_limit(&mut self, pid: u64) -> Result<(), IdeviceError> {
        let res = self
            .channel
            .call_method_with_reply(
                "requestDisableMemoryLimitsForPid:".into(),
                Some(vec![AuxValue::U32(pid as u32)]),
            )
            .await?;
        match res.data {
            Some(Value::Boolean(b)) => {
                if b {
                    Ok(())
                } else {
                    warn!("Failed to disable memory limit");
                    Err(DvtError::DisableMemoryLimitFailed.into())
                }
            }
            _ => {
                warn!("Did not receive bool response");
                Err(IdeviceError::UnexpectedResponse(
                    "expected boolean in disable memory limit response".into(),
                ))
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use plist::Uid;

    fn uid(n: u64) -> Value {
        Value::Uid(Uid::new(n))
    }

    /// An archived `NSError`, laid out as a device sends it: the first of `errors` with the next one underlying it, and
    /// so on, each with the given entries in its user info.
    fn error(errors: &[&[&str]]) -> Vec<u8> {
        let mut objects = vec![
            Value::String("$null".into()),
            Value::Boolean(false),
            crate::plist!({ "$classname": "NSError", "$classes": ["NSError", "NSObject"] }),
            Value::String("NSUnderlyingError".into()),
        ];
        let mut at = 1;
        for (depth, names) in errors.iter().enumerate() {
            let (mut keys, mut values) = (Vec::new(), Vec::new());
            for name in *names {
                keys.push(uid(objects.len() as u64));
                objects.push(Value::String((*name).into()));
                values.push(uid(objects.len() as u64));
                objects.push(Value::String(format!("{name} {depth}")));
            }
            let next = objects.len();
            if depth + 1 < errors.len() {
                objects.push(Value::Boolean(false));
                keys.push(uid(3));
                values.push(uid(next as u64));
            }
            let info = objects.len() as u64;
            objects.push(crate::plist!({ "NS.keys": keys, "NS.objects": values }));
            objects[at] = crate::plist!({ "$class": uid(2), "NSCode": 2, "NSUserInfo": uid(info) });
            at = next;
        }
        archive(objects)
    }

    fn archive(objects: Vec<Value>) -> Vec<u8> {
        let mut bytes = Vec::new();
        crate::plist!({ "$top": { "root": uid(1) }, "$objects": objects })
            .to_writer_binary(&mut bytes)
            .unwrap();
        bytes
    }

    fn reason(archive: &[u8]) -> String {
        // What `ns_keyed_archive` makes of an error is no PID.
        let decoded = Value::String("{ NSCode: 2, NSUserInfo: Uid(?) }".into());
        match launched_pid(Some(&decoded), Some(archive)) {
            Err(IdeviceError::InternalError(reason)) => reason,
            other => panic!("expected the device's reason, got {other:?}"),
        }
    }

    #[test]
    fn a_launch_answered_with_a_pid_is_that_pid() {
        for pid in [Value::Integer(42.into()), Value::String("42".into())] {
            assert_eq!(launched_pid(Some(&pid), None).unwrap(), 42);
        }
    }

    #[test]
    fn a_refused_launch_tells_the_devices_reason() {
        const REASON: &str = "NSLocalizedFailureReason";
        const DESCRIPTION: &str = "NSLocalizedDescription";
        let told = |errors: &[&[&str]]| reason(&error(errors));
        assert_eq!(told(&[&[DESCRIPTION, REASON]]), format!("{REASON} 0"));
        assert_eq!(told(&[&[DESCRIPTION]]), format!("{DESCRIPTION} 0"));
        assert_eq!(
            told(&[&[REASON], &[REASON], &[REASON]]),
            format!("{REASON} 2")
        );
        assert_eq!(told(&[&[REASON], &[]]), format!("{REASON} 0"));
    }

    #[test]
    fn an_answer_that_is_neither_is_unexpected() {
        let text = archive(vec![Value::Boolean(false), Value::String("text".into())]);
        for archive in [None, Some(text.as_slice()), Some(b"junk".as_slice())] {
            assert!(matches!(
                launched_pid(Some(&Value::Boolean(true)), archive),
                Err(IdeviceError::UnexpectedResponse(_))
            ));
        }
    }

    /// Kills process 765 on a device that answers with `answer`, and returns what came of it with the argument the device was
    /// sent.
    async fn killed(answer: Option<Vec<u8>>) -> (Result<(), IdeviceError>, AuxValue) {
        use crate::dvt::message::{Message, MessageHeader, PayloadHeader};
        use tokio::io::AsyncWriteExt;

        let (ours, mut device) = tokio::io::duplex(1 << 16);
        let device = tokio::spawn(async move {
            loop {
                let asked = Message::from_reader(&mut device).await.unwrap();
                let kills = asked.data == Some(Value::String("killPid:".into()));
                let (id, channel) = (
                    asked.message_header.identifier(),
                    asked.message_header.channel,
                );
                let mut reply = Message::new(
                    MessageHeader::new(0, 1, id, 1, channel, false),
                    PayloadHeader::method_invocation(),
                    None,
                    None,
                )
                .serialize();
                if let Some(archive) = answer.as_ref().filter(|_| kills) {
                    let length = archive.len() as u32;
                    // The length of the message, and of its payload, with the archive put after them.
                    reply[12..16].copy_from_slice(&(16 + length).to_le_bytes());
                    reply[40..44].copy_from_slice(&length.to_le_bytes());
                    reply.extend(archive);
                }
                device.write_all(&reply).await.unwrap();
                if kills {
                    return asked.aux.unwrap().values.remove(0);
                }
            }
        });
        let mut client = RemoteServerClient::new(ours);
        let result = ProcessControlClient::new(&mut client)
            .await
            .unwrap()
            .kill_app(765)
            .await;
        (result, device.await.unwrap())
    }

    #[tokio::test]
    async fn a_kill_sends_the_pid_as_an_object() {
        let (result, sent) = killed(None).await;
        result.unwrap();
        let AuxValue::Array(archive) = sent else {
            panic!("expected an archived object, got {sent:?}");
        };
        let pid = ns_keyed_archive::decode::from_bytes(&archive).unwrap();
        assert_eq!(parse_u64_value(&pid), Some(765));
    }

    #[tokio::test]
    async fn a_refused_kill_tells_the_devices_reason() {
        let (result, _) = killed(Some(error(&[&["NSLocalizedDescription"]]))).await;
        match result {
            Err(IdeviceError::InternalError(reason)) => {
                assert_eq!(reason, "NSLocalizedDescription 0")
            }
            other => panic!("expected the device's reason, got {other:?}"),
        }
    }
}
