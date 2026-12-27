/// Provision one disposable record in the same binary plist format consumed
/// by the Local node. Only the test runner knows the random plaintext.
pub fn local_user(data: &tempfile::TempDir, runtime: impl AsRef<std::path::Path>) -> String {
    local_user_at(data.path(), runtime)
}

pub fn local_user_at(data: &std::path::Path, runtime: impl AsRef<std::path::Path>) -> String {
    // Boot deliberately leaves populated nodes alone. Preserve all firmware
    // users and groups before adding the fixture, including staff and wheel.
    let template = runtime
        .as_ref()
        .join("rootfs/System/Library/DirectoryServices/DefaultLocalDB/Default");
    let node = data.join("private/var/db/dslocal/nodes/Default");
    for kind in ["users", "groups"] {
        let dest = node.join(kind);
        std::fs::create_dir_all(&dest).unwrap();
        for item in std::fs::read_dir(template.join(kind)).unwrap() {
            let item = item.unwrap();
            if item.file_type().unwrap().is_file()
                && item.path().extension().is_some_and(|x| x == "plist")
            {
                let mut out = std::fs::File::create_new(dest.join(item.file_name())).unwrap();
                std::io::copy(&mut std::fs::File::open(item.path()).unwrap(), &mut out).unwrap();
            }
        }
    }
    std::fs::create_dir_all(data.join("Users/wsmtest")).unwrap();

    use plist::{Dictionary, Value};
    use windows_sys::Win32::Security::Cryptography::{
        BCRYPT_HMAC_SHA512_ALG_HANDLE, BCryptDeriveKeyPBKDF2,
    };
    let mut random = [0; 16];
    let mut salt = [0; 32];
    getrandom::fill(&mut random).unwrap();
    getrandom::fill(&mut salt).unwrap();
    let password = format!("Tmp!{:032x}", u128::from_le_bytes(random));
    let mut entropy = [0; 128];
    let iterations = 35_000u64;
    // SAFETY: the slices are valid for their stated lengths and the output
    // points to a separate writable array for this synchronous call.
    let status = unsafe {
        BCryptDeriveKeyPBKDF2(
            BCRYPT_HMAC_SHA512_ALG_HANDLE,
            password.as_ptr(),
            password.len() as u32,
            salt.as_ptr(),
            salt.len() as u32,
            iterations,
            entropy.as_mut_ptr(),
            entropy.len() as u32,
            0,
        )
    };
    assert_eq!(status, 0);
    let mut params = Dictionary::new();
    params.insert("salt".into(), Value::Data(salt.into()));
    params.insert("iterations".into(), Value::Integer(iterations.into()));
    params.insert("entropy".into(), Value::Data(entropy.into()));
    let mut shadow = Dictionary::new();
    shadow.insert("SALTED-SHA512-PBKDF2".into(), Value::Dictionary(params));
    let mut blob = Vec::new();
    Value::Dictionary(shadow)
        .to_writer_binary(&mut blob)
        .unwrap();
    let mut record = Dictionary::new();
    for (key, value) in [
        ("name", "wsmtest"),
        ("realname", "WSM Test"),
        ("uid", "501"),
        ("gid", "20"),
        ("home", "/Users/wsmtest"),
        ("shell", "/bin/zsh"),
        ("generateduid", "EDE86E60-533F-42D7-BFBC-568B89038A9B"),
        ("passwd", "********"),
        (
            "authentication_authority",
            ";ShadowHash;HASHLIST:<SALTED-SHA512-PBKDF2>",
        ),
    ] {
        record.insert(key.into(), Value::Array(vec![Value::String(value.into())]));
    }
    record.insert(
        "ShadowHashData".into(),
        Value::Array(vec![Value::Data(blob)]),
    );
    let user = std::fs::File::create_new(node.join("users/wsmtest.plist")).unwrap();
    Value::Dictionary(record).to_writer_binary(user).unwrap();
    password
}
