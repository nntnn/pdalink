use crate::{DnsResolver, Server};
use boringtun::x25519::{PublicKey, StaticSecret};
use jni::{
    JNIEnv,
    objects::{GlobalRef, JByteArray, JClass, JString, JValue},
    sys::{JNI_FALSE, JNI_TRUE, jboolean, jbyteArray, jint, jlong, jlongArray},
};
use std::{
    collections::HashMap,
    net::{Ipv4Addr, SocketAddr},
    ptr,
    sync::{
        Arc, LazyLock, Mutex,
        atomic::{AtomicI64, Ordering},
    },
};
use zeroize::Zeroizing;

const PORT: u16 = 51820;

static SERVERS: LazyLock<Mutex<HashMap<jlong, Arc<Server>>>> = LazyLock::new(Mutex::default);
static NEXT_HANDLE: AtomicI64 = AtomicI64::new(1);

fn static_secret(env: &JNIEnv<'_>, raw: JByteArray<'_>) -> Option<StaticSecret> {
    let bytes = Zeroizing::new(env.convert_byte_array(raw).ok()?);
    let private: [u8; 32] = bytes.as_slice().try_into().ok()?;
    Some(StaticSecret::from(private))
}

fn server(handle: jlong) -> Option<Arc<Server>> {
    SERVERS.lock().ok()?.get(&handle).cloned()
}

fn dns_resolver(env: &JNIEnv<'_>, class: JClass<'_>) -> jni::errors::Result<DnsResolver> {
    let vm = env.get_java_vm()?;
    let class: GlobalRef = env.new_global_ref(class)?;
    Ok(Arc::new(move |query| {
        let mut env = vm.attach_current_thread().ok()?;
        let result = env.with_local_frame(4, |env| {
            let bytes = env.byte_array_from_slice(query)?;
            let target: &JClass<'_> = class.as_obj().into();
            let answer = env
                .call_static_method(target, "resolveDns", "([B)[B", &[JValue::Object(&bytes)])?
                .l()?;
            if answer.is_null() {
                return Ok::<_, jni::errors::Error>(None);
            }
            env.convert_byte_array(JByteArray::from(answer)).map(Some)
        });
        if result.is_err() {
            let _ = env.exception_clear();
        }
        result.ok().flatten()
    }))
}

#[unsafe(no_mangle)]
extern "system" fn Java_dev_pdalink_prototype_WireGuardNative_publicKey(
    env: JNIEnv<'_>,
    _: JClass<'_>,
    private: JByteArray<'_>,
) -> jbyteArray {
    static_secret(&env, private)
        .and_then(|private| {
            env.byte_array_from_slice(PublicKey::from(&private).as_bytes())
                .ok()
        })
        .map_or(ptr::null_mut(), JByteArray::into_raw)
}

#[unsafe(no_mangle)]
extern "system" fn Java_dev_pdalink_prototype_WireGuardNative_start(
    mut env: JNIEnv<'_>,
    class: JClass<'_>,
    address: JString<'_>,
    private: JByteArray<'_>,
) -> jlong {
    let Ok(address) = env.get_string(&address) else {
        return 0;
    };
    let Ok(address) = address.to_string_lossy().parse::<Ipv4Addr>() else {
        return 0;
    };
    if address.is_unspecified() || address.is_loopback() || address.is_multicast() {
        return 0;
    }
    let Some(private) = static_secret(&env, private) else {
        return 0;
    };
    let Ok(dns) = dns_resolver(&env, class) else {
        return 0;
    };
    let Ok((running, _)) = Server::start(SocketAddr::new(address.into(), PORT), private, dns)
    else {
        return 0;
    };
    let Ok(mut servers) = SERVERS.lock() else {
        return 0;
    };
    let handle = NEXT_HANDLE.fetch_add(1, Ordering::Relaxed);
    servers.insert(handle, Arc::new(running));
    handle
}

#[unsafe(no_mangle)]
extern "system" fn Java_dev_pdalink_prototype_WireGuardNative_setPeer(
    env: JNIEnv<'_>,
    _: JClass<'_>,
    handle: jlong,
    key: JByteArray<'_>,
    suffix: jint,
) -> jboolean {
    let (Some(running), Ok(suffix), Ok(bytes)) = (
        server(handle),
        u8::try_from(suffix),
        env.convert_byte_array(key),
    ) else {
        return JNI_FALSE;
    };
    if bytes
        .try_into()
        .is_ok_and(|key| running.set_peer(suffix, key))
    {
        JNI_TRUE
    } else {
        JNI_FALSE
    }
}

#[unsafe(no_mangle)]
extern "system" fn Java_dev_pdalink_prototype_WireGuardNative_removePeer(
    _: JNIEnv<'_>,
    _: JClass<'_>,
    handle: jlong,
    suffix: jint,
) {
    if let (Some(running), Ok(suffix)) = (server(handle), u8::try_from(suffix)) {
        running.remove_peer(suffix);
    }
}

#[cfg(feature = "test-peer")]
#[unsafe(no_mangle)]
extern "system" fn Java_dev_pdalink_prototype_WireGuardNative_addTestPeer(
    env: JNIEnv<'_>,
    _: JClass<'_>,
    handle: jlong,
    key: JByteArray<'_>,
    suffix: jint,
    ttl_millis: jlong,
) -> jboolean {
    let (Some(running), Ok(suffix), Ok(bytes), Ok(ttl)) = (
        server(handle),
        u8::try_from(suffix),
        env.convert_byte_array(key),
        u64::try_from(ttl_millis),
    ) else {
        return JNI_FALSE;
    };
    if bytes
        .try_into()
        .is_ok_and(|key| running.add_test_peer(suffix, key, std::time::Duration::from_millis(ttl)))
    {
        JNI_TRUE
    } else {
        JNI_FALSE
    }
}

#[cfg(feature = "test-peer")]
#[unsafe(no_mangle)]
extern "system" fn Java_dev_pdalink_prototype_WireGuardNative_removeTestPeer(
    _: JNIEnv<'_>,
    _: JClass<'_>,
    handle: jlong,
    suffix: jint,
) -> jboolean {
    if let (Some(running), Ok(suffix)) = (server(handle), u8::try_from(suffix))
        && running.remove_test_peer(suffix)
    {
        JNI_TRUE
    } else {
        JNI_FALSE
    }
}

#[unsafe(no_mangle)]
extern "system" fn Java_dev_pdalink_prototype_WireGuardNative_peerStats(
    env: JNIEnv<'_>,
    _: JClass<'_>,
    handle: jlong,
    suffix: jint,
) -> jlongArray {
    let (Some(running), Ok(suffix)) = (server(handle), u8::try_from(suffix)) else {
        return ptr::null_mut();
    };
    let stats = running.peer_stats(suffix);
    let Ok(reply) = env.new_long_array(5) else {
        return ptr::null_mut();
    };
    let [handshake, received, sent] = [stats.handshake_millis, stats.rx_bytes, stats.tx_bytes]
        .map(|n| n.min(i64::MAX as u64) as i64);
    // The Android listener binds an IPv4 Direct address.
    let endpoint = match stats.endpoint_ip {
        Some(std::net::IpAddr::V4(ip)) => i64::from(u32::from(ip)),
        _ => 0,
    };
    let age = stats
        .handshake_age
        .map_or(-1, |age| age.as_millis().min(i64::MAX as u128) as i64);
    let values = [handshake, received, sent, endpoint, age];
    if env.set_long_array_region(&reply, 0, &values).is_err() {
        return ptr::null_mut();
    }
    reply.into_raw()
}

#[unsafe(no_mangle)]
extern "system" fn Java_dev_pdalink_prototype_WireGuardNative_stop(
    _: JNIEnv<'_>,
    _: JClass<'_>,
    handle: jlong,
) {
    let removed = SERVERS
        .lock()
        .ok()
        .and_then(|mut servers| servers.remove(&handle));
    drop(removed);
}

#[unsafe(no_mangle)]
extern "system" fn Java_dev_pdalink_prototype_WireGuardNative_transportStats(
    env: JNIEnv<'_>,
    _class: JClass<'_>,
    handle: jlong,
) -> jlongArray {
    let Some(running) = server(handle) else {
        return ptr::null_mut();
    };
    let stats = running.transport_stats();
    let Ok(array) = env.new_long_array(5) else {
        return ptr::null_mut();
    };
    let values = [
        stats.would_block,
        stats.no_buffer,
        stats.retried,
        stats.dropped,
        stats.other_errors,
    ]
    .map(|value| value.min(jlong::MAX as u64) as jlong);
    if env.set_long_array_region(&array, 0, &values).is_err() {
        return ptr::null_mut();
    }
    array.into_raw()
}
