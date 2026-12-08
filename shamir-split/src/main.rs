use anyhow::{anyhow, bail, Context, Result};
use ed25519_dalek::SigningKey;
use rand::{rngs::OsRng, RngCore};
use std::{
    collections::HashSet,
    env,
    fmt::Write as _,
    fs,
    io::{Read, Write},
    path::Path,
};
use zeroize::Zeroizing;

const N: usize = 5; // total shares
const M: usize = 3; // threshold (any M can recover)
const SECRET_LEN: usize = 64;
/// Only list which share subsets recover a valid keypair if there are at most this many subsets.
const MAX_DIAGNOSTIC_SUBSETS: usize = 256;
/// Key and share files are a few hundred bytes; refuse anything larger than this.
const MAX_INPUT_FILE: usize = 16 * 1024;
/// Base58 of 64 bytes is at most 88 characters.
const B58_BUF: usize = 128;

// Share line format (one line per share):
// ss1:<m>:<x>:<y_base58>
// where share bytes are [x || y...] and y_i = f_i(x) for a random degree-(m-1) polynomial f_i over
// GF(2^8) (polynomial 0x11d, as in gf256 0.3's `shamir` module) with f_i(0) = secret byte i.
const SHARE_PREFIX: &str = "ss1";

/// GF(2^8) with the same polynomial and generator as gf256 0.3's `shamir` module, in Barret mode so
/// that multiplication and division don't index tables with secret bytes (gf256's own `shamir`
/// module does the same; its default `gf256` type is table-based).
#[allow(clippy::all)]
mod field {
    #[gf256::gf::gf(polynomial = 0x11d, generator = 0x2, barret)]
    pub type gf256ct;
}
use field::gf256ct;

type Keypair = Zeroizing<[u8; SECRET_LEN]>;

/// One decoded share: `x` and the 64 bytes of `y`.
struct Share {
    x: u8,
    y: Zeroizing<Vec<u8>>,
}

#[derive(Debug, Default, PartialEq)]
struct RecoverOpts {
    out: Option<String>,
    expect_pubkey: Option<String>,
    allow_non_keypair: bool,
    shares: Vec<String>,
}

fn main() -> Result<()> {
    let args: Vec<String> = match env::args_os().map(|a| a.into_string()).collect() {
        Ok(args) => args,
        Err(_) => {
            eprintln!("arguments must be valid UTF-8");
            print_usage("shamir-split");
            std::process::exit(2);
        }
    };
    let bin = args.first().map(String::as_str).unwrap_or("shamir-split");

    match args.get(1).map(String::as_str) {
        Some("split") if args.len() == 3 => cmd_split(Path::new(&args[2])),
        Some("recover") => match parse_recover_args(&args[2..]) {
            Ok(opts) => cmd_recover(&opts),
            Err(msg) => {
                eprintln!("{msg}\n");
                print_usage(bin);
                std::process::exit(2);
            }
        },
        _ => {
            print_usage(bin);
            std::process::exit(2);
        }
    }
}

fn print_usage(bin: &str) {
    eprintln!(
        "Usage:\n  {bin} split <path-to-solana-keypair-file>\n  {bin} recover [options] <share-file-1> <share-file-2> [share-file-3 ...]\n\n\
         recover options:\n\
         \x20 --out <path>             write the keypair JSON to a new file created with mode 0600\n\
         \x20                          (never overwrites) instead of stdout\n\
         \x20 --expect-pubkey <base58> fail unless the recovered keypair has this public key\n\
         \x20 --allow-non-keypair      recover a 64-byte secret that is not an Ed25519 keypair (only\n\
         \x20                          for shares made by older versions; needs more than {M} shares\n\
         \x20                          so they can be cross-checked)\n\
         \x20 --                       treat every later argument as a share file\n\n\
         recover checks that every share agrees and that the result is a valid Ed25519 keypair, and\n\
         prints its public key to stderr. Nothing is output if any check fails.\n\nDefaults:\n  N={N} M={M}\n"
    );
}

fn parse_recover_args(args: &[String]) -> std::result::Result<RecoverOpts, String> {
    let mut opts = RecoverOpts::default();
    let mut i = 0;
    let mut only_files = false;
    while i < args.len() {
        let a = args[i].as_str();
        if only_files {
            opts.shares.push(a.to_string());
            i += 1;
            continue;
        }
        let (name, inline) = match a.split_once('=') {
            Some((n, v)) if n.starts_with("--") => (n, Some(v.to_string())),
            _ => (a, None),
        };
        let value = |i: &mut usize| -> std::result::Result<String, String> {
            if let Some(v) = inline.clone() {
                return Ok(v);
            }
            *i += 1;
            match args.get(*i) {
                Some(v) if !v.starts_with('-') => Ok(v.clone()),
                _ => Err(format!("{name} needs a value")),
            }
        };
        match name {
            "--out" => {
                if opts.out.replace(value(&mut i)?).is_some() {
                    return Err("--out given twice".into());
                }
            }
            "--expect-pubkey" => {
                if opts.expect_pubkey.replace(value(&mut i)?).is_some() {
                    return Err("--expect-pubkey given twice".into());
                }
            }
            "--allow-non-keypair" if inline.is_none() => opts.allow_non_keypair = true,
            "--" if inline.is_none() => only_files = true,
            _ if a.starts_with('-') => return Err(format!("unknown option {a}")),
            _ => opts.shares.push(a.to_string()),
        }
        i += 1;
    }
    if opts.shares.len() < M {
        return Err(format!("need at least {M} share files"));
    }
    if opts.allow_non_keypair && opts.expect_pubkey.is_some() {
        return Err("--allow-non-keypair and --expect-pubkey can't be combined".into());
    }
    if opts.allow_non_keypair && opts.shares.len() <= M {
        return Err(format!(
            "--allow-non-keypair needs more than {M} shares, so that they can be cross-checked"
        ));
    }
    if let Some(pk) = &opts.expect_pubkey {
        match bs58::decode(pk).into_vec() {
            Ok(b) if b.len() == 32 => {}
            _ => return Err(format!("--expect-pubkey {pk} is not a base58 public key")),
        }
    }
    Ok(opts)
}

fn cmd_split(path: &Path) -> Result<()> {
    let secret = parse_solana_secret_file(path)?;
    let pubkey = keypair_pubkey(&secret).context(
        "refusing to split: the file is not a valid Solana keypair (bytes 32..64 must be the public key of bytes 0..32)",
    )?;

    let shares = generate_shares(&secret[..], N, M, &mut OsRng)?;

    // Self-check before anything is printed: every M-subset must give back exactly this keypair.
    for subset in combinations(shares.len(), M) {
        let picked: Vec<&Share> = subset.iter().map(|&i| &shares[i]).collect();
        let recovered = interpolate_secret(&picked);
        if recovered[..] != secret[..] {
            bail!("internal error: shares {:?} do not reconstruct the input", subset);
        }
    }

    // Sized so the buffer never reallocates (a reallocation would leave unwiped share copies behind).
    let path_text = path.display().to_string();
    let mut out = Zeroizing::new(String::with_capacity(512 + path_text.len()));
    let _ = writeln!(out, "input_path={}", path_text);
    let _ = writeln!(out, "pubkey={}", pubkey);
    let _ = writeln!(out, "secret_len_bytes={}", secret.len());
    let _ = writeln!(out, "N={} M={}\n", N, M);
    for (i, sh) in shares.iter().enumerate() {
        let line = encode_share_line(sh)?;
        let _ = writeln!(out, "{:02}: {}", i + 1, line.as_str());
    }
    write_stdout(out.as_bytes())
}

fn cmd_recover(opts: &RecoverOpts) -> Result<()> {
    let mut shares: Vec<Share> = Vec::with_capacity(opts.shares.len());
    for p in &opts.shares {
        let p = Path::new(p);
        let raw = read_small_file(p)?;
        let line = raw.trim_start_matches('\u{feff}').trim();
        if line.is_empty() {
            bail!("share file {} is empty", p.display());
        }
        let share = decode_share_line(line)
            .with_context(|| format!("failed to parse share in {}", p.display()))?;
        shares.push(share);
    }

    let secret = match recover_secret(&shares, !opts.allow_non_keypair) {
        Ok(secret) => secret,
        Err(e) => {
            let paths: Vec<&str> = opts.shares.iter().map(String::as_str).collect();
            return match valid_subsets_hint(&shares, &paths) {
                Some(hint) => Err(anyhow!("{e:#}\n{hint}")),
                None => Err(e),
            };
        }
    };

    let label = if opts.allow_non_keypair {
        match keypair_pubkey(&secret) {
            Ok(pk) => format!("keypair {pk}"),
            Err(_) => {
                eprintln!(
                    "WARNING: the recovered 64 bytes are NOT a valid Ed25519 keypair; all shares agree, so they are what was split"
                );
                "64-byte secret".to_string()
            }
        }
    } else {
        let pk = keypair_pubkey(&secret)?;
        if let Some(expected) = &opts.expect_pubkey {
            if &pk != expected {
                bail!(
                    "recovered keypair {pk} is not the expected {expected}: these shares belong to another key; nothing was output"
                );
            }
        }
        format!("keypair {pk}")
    };

    let json = keypair_json(&secret);
    match &opts.out {
        Some(path) => {
            let path = Path::new(path);
            write_new_private_file(path, json.as_bytes())?;
            eprintln!("recovered {} written to {}", label, path.display());
        }
        None => {
            let mut line = Zeroizing::new(String::with_capacity(json.len() + 1));
            line.push_str(&json);
            line.push('\n');
            write_stdout(line.as_bytes())?;
            eprintln!("recovered {}", label);
        }
    }
    Ok(())
}

/// Checks the shares and reconstructs the secret.
///
/// Fails unless (a) the shares have distinct x-coordinates, (b) every share beyond the first `M`
/// lies on the same polynomials as the first `M`, and (c) when `require_keypair`, the result is a
/// valid Ed25519 keypair.
fn recover_secret(shares: &[Share], require_keypair: bool) -> Result<Keypair> {
    let mut seen = HashSet::new();
    for sh in shares {
        if sh.y.len() != SECRET_LEN {
            bail!("unexpected share length {} (expected {})", sh.y.len(), SECRET_LEN);
        }
        if !seen.insert(sh.x) {
            bail!(
                "two of the shares are both share #{} (the same file given twice, or shares from different splits); nothing was recovered",
                sh.x
            );
        }
    }
    if shares.len() < M {
        bail!("not enough shares: provided {}, need at least {}", shares.len(), M);
    }

    let base: Vec<&Share> = shares[..M].iter().collect();
    let secret = interpolate_secret(&base);

    // Every extra share must lie on the same polynomials. Replacing the last base share by the extra
    // one is enough: if both reconstructions agree at x = 0 they agree at M points (0 and the M-1
    // shared xs, none of which is 0), so the two degree-(M-1) polynomials are identical.
    for extra in &shares[M..] {
        let mut alt = base.clone();
        alt[M - 1] = extra;
        if interpolate_secret(&alt)[..] != secret[..] {
            bail!(
                "shares are inconsistent: at least one is corrupted or comes from a different split; nothing was recovered"
            );
        }
    }

    if require_keypair {
        keypair_pubkey(&secret).context(
            "recovered bytes are not a valid Solana keypair: a share is corrupted, the shares come from different splits, \
             or the split secret was not a keypair (see --allow-non-keypair); nothing was recovered",
        )?;
    }
    Ok(secret)
}

/// For a failed recovery: which `M`-share combinations give a valid keypair, and its public key.
/// Combinations that repeat an x-coordinate are skipped. `None` when the shares are malformed or
/// there are too many combinations to try.
fn valid_subsets_hint(shares: &[Share], paths: &[&str]) -> Option<String> {
    if shares.iter().any(|s| s.y.len() != SECRET_LEN)
        || shares.len() < M
        || subset_count(shares.len(), M) > MAX_DIAGNOSTIC_SUBSETS
    {
        return None;
    }
    let good: Vec<String> = combinations(shares.len(), M)
        .into_iter()
        .filter_map(|subset| {
            let picked: Vec<&Share> = subset.iter().map(|&i| &shares[i]).collect();
            let xs: HashSet<u8> = picked.iter().map(|s| s.x).collect();
            if xs.len() != picked.len() {
                return None;
            }
            let pk = keypair_pubkey(&interpolate_secret(&picked)).ok()?;
            let files: Vec<&str> = subset.iter().map(|&i| paths[i]).collect();
            Some(format!("  {} -> {}", files.join(" + "), pk))
        })
        .collect();
    Some(if good.is_empty() {
        format!("No combination of {M} of these shares gives a valid keypair.")
    } else {
        format!(
            "These combinations give a valid keypair; use one only if its public key is the expected one:\n{}",
            good.join("\n")
        )
    })
}

/// Splits `secret` into `n` shares with threshold `m`.
///
/// Each secret byte gets its own polynomial with the secret as the constant term and m-1
/// coefficients drawn uniformly from all of GF(2^8), zero included. (gf256 0.3's own `generate`
/// excludes zero, so every 2-of-n share byte differs from its secret byte.)
fn generate_shares(
    secret: &[u8],
    n: usize,
    m: usize,
    rng: &mut impl RngCore,
) -> Result<Vec<Share>> {
    if m < 2 || m > n || n > 255 {
        bail!("invalid share parameters n={n} m={m}");
    }
    let mut coeffs = Zeroizing::new(vec![0u8; secret.len() * (m - 1)]);
    rng.try_fill_bytes(&mut coeffs[..])
        .map_err(|e| anyhow!("OS random number generator failed: {e}"))?;

    let mut shares: Vec<Share> = (1..=n)
        .map(|x| Share {
            x: x as u8,
            y: Zeroizing::new(Vec::with_capacity(secret.len())),
        })
        .collect();
    for (i, s) in secret.iter().enumerate() {
        let higher = &coeffs[i * (m - 1)..(i + 1) * (m - 1)];
        for share in shares.iter_mut() {
            let x = gf256ct::new(share.x);
            // Horner: ((c_{m-1}·x + c_{m-2})·x + … + c_1)·x + secret
            let mut acc = gf256ct::new(0);
            for c in higher.iter().rev() {
                acc = acc * x + gf256ct::new(*c);
            }
            acc = acc * x + gf256ct::new(*s);
            share.y.push(acc.get());
        }
    }
    Ok(shares)
}

/// Lagrange interpolation at x = 0, byte by byte. The caller guarantees distinct non-zero xs and
/// 64-byte ys.
fn interpolate_secret(shares: &[&Share]) -> Keypair {
    // Basis weights l_i = Π_{j≠i} x_j / (x_j − x_i) depend only on the public xs.
    let weights: Vec<gf256ct> = shares
        .iter()
        .enumerate()
        .map(|(i, si)| {
            let xi = gf256ct::new(si.x);
            shares
                .iter()
                .enumerate()
                .filter(|(j, _)| *j != i)
                .fold(gf256ct::new(1), |acc, (_, sj)| {
                    let xj = gf256ct::new(sj.x);
                    acc * (xj / (xj - xi))
                })
        })
        .collect();

    let mut secret = Zeroizing::new([0u8; SECRET_LEN]);
    for (b, out) in secret.iter_mut().enumerate() {
        let mut acc = gf256ct::new(0);
        for (share, w) in shares.iter().zip(&weights) {
            acc += *w * gf256ct::new(share.y[b]);
        }
        *out = acc.get();
    }
    secret
}

/// Returns the base58 public key if bytes 32..64 are the Ed25519 public key of seed bytes 0..32.
fn keypair_pubkey(secret: &[u8; SECRET_LEN]) -> Result<String> {
    let key = SigningKey::from_keypair_bytes(secret)
        .map_err(|_| anyhow!("public key half does not match the private key half"))?;
    Ok(bs58::encode(key.verifying_key().as_bytes()).into_string())
}

/// `[b0,b1,...,b63]`, built in a buffer that never reallocates.
fn keypair_json(secret: &[u8; SECRET_LEN]) -> Zeroizing<String> {
    let mut json = Zeroizing::new(String::with_capacity(2 + SECRET_LEN * 4));
    json.push('[');
    for (i, b) in secret.iter().enumerate() {
        if i > 0 {
            json.push(',');
        }
        let _ = write!(json, "{}", b);
    }
    json.push(']');
    json
}

/// All `k`-element index subsets of `0..n`, in lexicographic order.
fn combinations(n: usize, k: usize) -> Vec<Vec<usize>> {
    fn go(start: usize, n: usize, k: usize, cur: &mut Vec<usize>, out: &mut Vec<Vec<usize>>) {
        if cur.len() == k {
            out.push(cur.clone());
            return;
        }
        for i in start..n {
            if n - i < k - cur.len() {
                break;
            }
            cur.push(i);
            go(i + 1, n, k, cur, out);
            cur.pop();
        }
    }
    let mut out = Vec::new();
    if k <= n {
        go(0, n, k, &mut Vec::with_capacity(k), &mut out);
    }
    out
}

/// C(n, k), saturating at `usize::MAX`.
fn subset_count(n: usize, k: usize) -> usize {
    if k > n {
        return 0;
    }
    let k = k.min(n - k);
    let mut c: u128 = 1;
    for i in 0..k {
        c = c * (n - i) as u128 / (i + 1) as u128;
        if c > usize::MAX as u128 {
            return usize::MAX;
        }
    }
    c as usize
}

/// Reads a small text file into a pre-sized buffer, so no partial copies are left behind by
/// reallocation, and refuses anything larger than `MAX_INPUT_FILE`.
fn read_small_file(path: &Path) -> Result<Zeroizing<String>> {
    let file =
        fs::File::open(path).with_context(|| format!("failed to read {}", path.display()))?;
    let mut buf = Zeroizing::new(String::with_capacity(MAX_INPUT_FILE + 1));
    file.take(MAX_INPUT_FILE as u64 + 1)
        .read_to_string(&mut buf)
        .with_context(|| format!("failed to read {}", path.display()))?;
    if buf.len() > MAX_INPUT_FILE {
        bail!("{} is larger than {} bytes", path.display(), MAX_INPUT_FILE);
    }
    Ok(buf)
}

/// Writes straight to file descriptor 1 (through a duplicate of it), bypassing std's stdout
/// buffer, which is never wiped. A broken pipe is an error. A stdout that was closed when the process
/// started is reopened on /dev/null by Rust's runtime, so that case can't be detected here.
fn write_stdout(bytes: &[u8]) -> Result<()> {
    #[cfg(unix)]
    {
        use std::os::fd::AsFd;
        let fd = std::io::stdout()
            .as_fd()
            .try_clone_to_owned()
            .context("failed to open stdout")?;
        fs::File::from(fd)
            .write_all(bytes)
            .context("failed to write to stdout")?;
    }
    #[cfg(not(unix))]
    {
        let mut out = std::io::stdout().lock();
        out.write_all(bytes)
            .and_then(|_| out.flush())
            .context("failed to write to stdout")?;
    }
    Ok(())
}

fn write_new_private_file(path: &Path, bytes: &[u8]) -> Result<()> {
    let mut opts = fs::OpenOptions::new();
    opts.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        opts.mode(0o600);
    }
    let mut file = opts
        .open(path)
        .with_context(|| format!("failed to create {} (it must not exist yet)", path.display()))?;
    if let Err(e) = file.write_all(bytes).and_then(|_| file.sync_all()) {
        drop(file);
        let _ = fs::remove_file(path);
        return Err(e).with_context(|| format!("failed to write {}; it was removed", path.display()));
    }
    Ok(())
}

fn encode_share_line(share: &Share) -> Result<Zeroizing<String>> {
    if share.y.len() != SECRET_LEN {
        bail!(
            "unexpected share length: got {}, expected {}",
            share.y.len(),
            SECRET_LEN
        );
    }
    let mut buf = Zeroizing::new([0u8; B58_BUF]);
    let n = bs58::encode(&share.y[..])
        .onto(&mut buf[..])
        .map_err(|e| anyhow!("base58 encode failed: {e}"))?;
    let y_b58 = std::str::from_utf8(&buf[..n]).expect("base58 is ASCII");
    let mut line = Zeroizing::new(String::with_capacity(16 + n));
    let _ = write!(line, "{}:{}:{}:{}", SHARE_PREFIX, M, share.x, y_b58);
    Ok(line)
}

fn decode_share_line(line: &str) -> Result<Share> {
    let trimmed = line.trim_start_matches('\u{feff}').trim();
    let maybe = trimmed.splitn(2, ": ").collect::<Vec<_>>();
    let core = if maybe.len() == 2 && maybe[0].chars().all(|c| c.is_ascii_digit()) {
        maybe[1].trim()
    } else {
        trimmed
    };

    let parts: Vec<&str> = core.split(':').collect();
    if parts.len() != 4 {
        bail!("invalid share format");
    }
    if parts[0] != SHARE_PREFIX {
        bail!("invalid share prefix");
    }

    let m: usize = parts[1].parse().context("invalid m")?;
    let x_u: u8 = parts[2]
        .parse::<u16>()
        .context("invalid x")?
        .try_into()
        .map_err(|_| anyhow!("x out of range"))?;

    // This tool only makes M-of-N shares; any other threshold is a typo or a foreign share.
    if m != M {
        bail!("share threshold is {} but this tool only makes {}-of-{} shares", m, M, N);
    }
    if x_u == 0 {
        bail!("x must be in 1..=255");
    }

    let mut buf = Zeroizing::new([0u8; B58_BUF]);
    let n = bs58::decode(parts[3])
        .onto(&mut buf[..])
        .map_err(|_| anyhow!("share data is not valid base58 (or is too long)"))?;
    if n != SECRET_LEN {
        bail!("share y length {} != {}", n, SECRET_LEN);
    }

    Ok(Share {
        x: x_u,
        y: Zeroizing::new(buf[..n].to_vec()),
    })
}

fn is_hex(s: &str) -> bool {
    let t = s.trim();
    let t = t.strip_prefix("0x").unwrap_or(t);
    !t.is_empty() && t.len() % 2 == 0 && t.chars().all(|c| c.is_ascii_hexdigit())
}

fn hex_to_bytes(s: &str) -> Result<Zeroizing<Vec<u8>>> {
    let t = s.trim();
    let t = t.strip_prefix("0x").unwrap_or(t);
    if t.len() % 2 != 0 {
        bail!("hex string must have even length");
    }
    let mut out = Zeroizing::new(Vec::with_capacity(t.len() / 2));
    for i in (0..t.len()).step_by(2) {
        let byte = u8::from_str_radix(&t[i..i + 2], 16)
            .map_err(|_| anyhow!("invalid hex keypair file"))?;
        out.push(byte);
    }
    Ok(out)
}

fn to_keypair(bytes: &[u8], what: &str) -> Result<Keypair> {
    if bytes.len() != SECRET_LEN {
        bail!("unexpected {} key length {}", what, bytes.len());
    }
    let mut out = Zeroizing::new([0u8; SECRET_LEN]);
    out.copy_from_slice(bytes);
    Ok(out)
}

/// Parses a `[n, n, ...]` keypair file without an intermediate growable buffer. Error messages
/// name positions, never values.
fn parse_json_keypair(s: &str) -> Result<Keypair> {
    let inner = s
        .strip_prefix('[')
        .and_then(|t| t.strip_suffix(']'))
        .ok_or_else(|| anyhow!("failed to parse JSON keypair: expected [ ... ]"))?;
    let mut out = Zeroizing::new([0u8; SECRET_LEN]);
    let mut count = 0;
    for (i, tok) in inner.split(',').enumerate() {
        if i >= SECRET_LEN {
            bail!("unexpected JSON key length (more than {} values)", SECRET_LEN);
        }
        let tok = tok.trim();
        if tok.is_empty() || !tok.bytes().all(|c| c.is_ascii_digit()) {
            bail!("failed to parse JSON keypair: value {} is not a number", i);
        }
        out[i] = tok
            .parse::<u8>()
            .map_err(|_| anyhow!("byte out of range at index {}", i))?;
        count = i + 1;
    }
    if count != SECRET_LEN {
        bail!("unexpected JSON key length {}", count);
    }
    Ok(out)
}

fn parse_solana_secret_file(path: &Path) -> Result<Keypair> {
    let raw = read_small_file(path)?;
    let s = raw.trim_start_matches('\u{feff}').trim();

    if s.starts_with('[') {
        return parse_json_keypair(s);
    }

    if is_hex(s) {
        return to_keypair(&hex_to_bytes(s)?, "hex");
    }

    let mut buf = Zeroizing::new([0u8; B58_BUF]);
    let n = bs58::decode(s)
        .onto(&mut buf[..])
        .map_err(|_| anyhow!("not a valid JSON, hex or base58 keypair file"))?;
    to_keypair(&buf[..n], "base58")
}

#[cfg(test)]
mod tests {
    use super::*;

    fn keypair(seed_byte: u8) -> Keypair {
        let key = SigningKey::from_bytes(&[seed_byte; 32]);
        Zeroizing::new(key.to_keypair_bytes())
    }

    fn split(secret: &Keypair) -> Vec<Share> {
        generate_shares(&secret[..], N, M, &mut OsRng).unwrap()
    }

    fn reparse(sh: &Share) -> Share {
        decode_share_line(&encode_share_line(sh).unwrap()).unwrap()
    }

    fn recover(shares: &[Share]) -> Result<Keypair> {
        recover_secret(shares, true)
    }

    /// Changes one base58 character of a share line at `pos` (counted from the end).
    fn corrupt_at(sh: &Share, pos: usize) -> Share {
        let line = encode_share_line(sh).unwrap();
        let mut chars: Vec<char> = line.chars().collect();
        let i = chars.len() - 1 - pos;
        chars[i] = if chars[i] == 'A' { 'B' } else { 'A' };
        let bad: String = chars.into_iter().collect();
        decode_share_line(&bad).unwrap()
    }

    fn corrupt(sh: &Share) -> Share {
        corrupt_at(sh, 0)
    }

    fn args(a: &[&str]) -> Vec<String> {
        a.iter().map(|s| s.to_string()).collect()
    }

    #[test]
    fn every_threshold_subset_and_all_shares_recover() {
        let secret = keypair(7);
        let shares = split(&secret);
        for subset in combinations(N, M) {
            let picked: Vec<Share> = subset.iter().map(|&i| reparse(&shares[i])).collect();
            assert_eq!(recover(&picked).unwrap()[..], secret[..], "{subset:?}");
        }
        let all: Vec<Share> = shares.iter().map(reparse).collect();
        assert_eq!(recover(&all).unwrap()[..], secret[..]);
        let reversed: Vec<Share> = shares.iter().rev().map(reparse).collect();
        assert_eq!(recover(&reversed).unwrap()[..], secret[..]);
        // Fewer than M shares never recover.
        let short: Vec<Share> = shares[..M - 1].iter().map(reparse).collect();
        assert!(recover(&short).is_err());
    }

    #[test]
    fn split_writes_the_compiled_settings() {
        let shares = split(&keypair(8));
        assert_eq!(shares.len(), N);
        let line = encode_share_line(&shares[0]).unwrap();
        assert!(line.starts_with(&format!("ss1:{M}:1:")), "{}", line.as_str());
    }

    #[test]
    fn compatible_with_gf256_shamir_both_ways() {
        // Existing shares were made by gf256::shamir::generate and must keep recovering; the old
        // reconstruct must also read new shares.
        let secret = keypair(9);
        let old = ::gf256::shamir::shamir::generate(&secret[..], N, M);
        let shares: Vec<Share> = old
            .iter()
            .map(|raw| Share {
                x: raw[0],
                y: Zeroizing::new(raw[1..].to_vec()),
            })
            .collect();
        for subset in combinations(N, M) {
            let picked: Vec<Share> = subset.iter().map(|&i| reparse(&shares[i])).collect();
            assert_eq!(recover(&picked).unwrap()[..], secret[..]);
        }
        let all: Vec<Share> = shares.iter().map(reparse).collect();
        assert_eq!(recover(&all).unwrap()[..], secret[..]);

        let new = split(&secret);
        let raw: Vec<Vec<u8>> = new
            .iter()
            .map(|s| {
                let mut v = vec![s.x];
                v.extend_from_slice(&s.y);
                v
            })
            .collect();
        for subset in combinations(N, M) {
            let picked: Vec<&Vec<u8>> = subset.iter().map(|&i| &raw[i]).collect();
            assert_eq!(::gf256::shamir::shamir::reconstruct(&picked), secret.to_vec());
        }
    }

    #[test]
    fn a_corrupted_share_among_more_than_m_is_rejected_in_either_half() {
        let secret = keypair(11);
        let shares = split(&secret);
        // pos 0 hits the public-key half of the share bytes; pos 80 the seed half.
        for pos in [0, 40, 80] {
            for bad in 0..N {
                let set: Vec<Share> = (0..N)
                    .map(|i| {
                        if i == bad {
                            corrupt_at(&shares[i], pos)
                        } else {
                            reparse(&shares[i])
                        }
                    })
                    .collect();
                let err = recover(&set).unwrap_err().to_string();
                assert!(err.contains("inconsistent"), "{err}");
            }
        }
    }

    #[test]
    fn a_corrupted_share_among_exactly_m_is_rejected_in_either_half() {
        let secret = keypair(13);
        let shares = split(&secret);
        for pos in [0, 40, 80] {
            let mut set: Vec<Share> = shares[..M - 1].iter().map(reparse).collect();
            set.push(corrupt_at(&shares[M - 1], pos));
            let err = format!("{:#}", recover(&set).unwrap_err());
            assert!(err.contains("not a valid Solana keypair"), "{err}");
        }
    }

    #[test]
    fn shares_from_different_splits_are_rejected() {
        let secret = keypair(15);
        let a = split(&secret);
        let b = split(&secret);
        // Same key, different polynomials.
        let mut set: Vec<Share> = a[..M - 1].iter().map(reparse).collect();
        set.push(reparse(&b[M - 1]));
        assert!(recover(&set).is_err());
        // Different key in an extra share.
        let other = split(&keypair(16));
        let mut set: Vec<Share> = a[..M].iter().map(reparse).collect();
        set.push(reparse(&other[M]));
        assert!(recover(&set).is_err());
    }

    #[test]
    fn hint_names_the_good_subset_and_its_pubkey() {
        let secret = keypair(17);
        let pk = keypair_pubkey(&secret).unwrap();
        let shares = split(&secret);
        let names: Vec<String> = (1..=N).map(|i| format!("s{i}")).collect();
        let paths: Vec<&str> = names.iter().map(String::as_str).collect();
        // First M shares good, share M+1 corrupted: exactly one good subset.
        let mut set: Vec<Share> = shares[..M].iter().map(reparse).collect();
        set.push(corrupt(&shares[M]));
        let hint = valid_subsets_hint(&set, &paths[..M + 1]).unwrap();
        let good = paths[..M].join(" + ");
        assert!(hint.ends_with(&format!("\n  {good} -> {pk}")), "{hint}");
        assert_eq!(hint.matches(" -> ").count(), 1, "{hint}");
        // A1, B1, A2..AM: two splits share x = 1; the hint still finds A1..AM.
        let other = split(&secret);
        let mut mixed = vec![reparse(&shares[0]), reparse(&other[0])];
        mixed.extend(shares[1..M].iter().map(reparse));
        assert!(recover(&mixed).is_err());
        let mut mixed_names = vec!["a1".to_string(), "b1".to_string()];
        mixed_names.extend((2..=M).map(|i| format!("a{i}")));
        let mixed_paths: Vec<&str> = mixed_names.iter().map(String::as_str).collect();
        let hint = valid_subsets_hint(&mixed, &mixed_paths).unwrap();
        let good = std::iter::once("a1")
            .chain(mixed_paths[2..].iter().copied())
            .collect::<Vec<_>>()
            .join(" + ");
        assert!(hint.ends_with(&format!("\n  {good} -> {pk}")), "{hint}");
    }

    #[test]
    fn invalid_keypair_is_refused_unless_allowed() {
        let mut bytes = Zeroizing::new([0u8; SECRET_LEN]);
        for (i, b) in bytes.iter_mut().enumerate() {
            *b = i as u8;
        }
        assert!(keypair_pubkey(&bytes).is_err());
        assert!(keypair_pubkey(&keypair(1)).is_ok());
        // Shares of a non-keypair secret (as older versions allowed): refused by default, recovered
        // with the keypair check off as long as all shares agree.
        let shares = generate_shares(&bytes[..], N, M, &mut OsRng).unwrap();
        let all: Vec<Share> = shares.iter().map(reparse).collect();
        assert!(recover(&all).is_err());
        assert_eq!(recover_secret(&all, false).unwrap()[..], bytes[..]);
        let mut bad: Vec<Share> = shares[..N - 1].iter().map(reparse).collect();
        bad.push(corrupt(&shares[N - 1]));
        assert!(recover_secret(&bad, false).is_err());
    }

    #[test]
    fn wrong_threshold_malformed_lines_duplicates_and_too_few_are_rejected() {
        let shares = split(&keypair(19));
        let line = encode_share_line(&shares[0]).unwrap();
        let prefix = format!("ss1:{M}:");
        for wrong in [1, 2, 4, 256] {
            assert!(decode_share_line(&line.replacen(&prefix, &format!("ss1:{wrong}:"), 1)).is_err());
        }
        assert!(decode_share_line(&format!("\u{feff}{}", line.as_str())).is_ok());
        assert!(decode_share_line(&format!("01: {}\r\n", line.as_str())).is_ok());
        let dup: Vec<Share> = std::iter::repeat_with(|| reparse(&shares[0])).take(M).collect();
        assert!(recover(&dup).is_err());
        assert!(recover(&[reparse(&shares[0])]).is_err());
    }

    #[test]
    fn coefficients_include_zero() {
        // With a zero coefficient allowed, a 2-of-n share byte equals its secret byte with
        // probability 1/256. gf256 0.3 makes that impossible. Over 64 bytes × 3 shares × 400 splits
        // (~300 expected hits) fewer than 100 would be astronomically unlikely.
        let secret = keypair(21);
        let mut hits = 0;
        for _ in 0..400 {
            for sh in split(&secret) {
                hits += sh.y.iter().zip(secret.iter()).filter(|(y, s)| y == s).count();
            }
        }
        assert!(hits > 100, "share bytes almost never equal secret bytes ({hits} hits)");
    }

    #[test]
    fn json_keypair_parsing() {
        let kp = keypair(23);
        let json = keypair_json(&kp);
        assert_eq!(parse_json_keypair(&json).unwrap()[..], kp[..]);
        let pretty = json.replace(',', ",\n  ").replace('[', "[\n  ").replace(']', "\n]");
        assert_eq!(parse_json_keypair(&pretty).unwrap()[..], kp[..]);
        assert!(parse_json_keypair("[1,2,3]").is_err());
        assert!(parse_json_keypair(&json.replacen('[', "[256,", 1)).is_err());
        assert!(parse_json_keypair(&json.replacen(']', ",]", 1)).is_err());
        assert!(parse_json_keypair(&json.replacen("[", "[-", 1)).is_err());
        let err = parse_json_keypair(&json.replacen(']', ",999]", 1)).unwrap_err().to_string();
        assert!(!err.contains("999"));
        // JSON output is exactly what serde_json writes for a byte array.
        assert_eq!(json.as_str(), serde_json_like(&kp[..]));
    }

    fn serde_json_like(b: &[u8]) -> String {
        format!("[{}]", b.iter().map(|x| x.to_string()).collect::<Vec<_>>().join(","))
    }

    #[test]
    fn recover_argument_parsing() {
        // Enough share file names for the compiled threshold, and one more.
        let names: Vec<String> = (0..=M).map(|i| format!("s{i}")).collect();
        let files: Vec<&str> = names[..M].iter().map(String::as_str).collect();
        let more: Vec<&str> = names.iter().map(String::as_str).collect();
        let with = |pre: &[&str], post: &[&str], f: &[&str]| -> Vec<String> {
            let mut v: Vec<&str> = pre.to_vec();
            v.extend_from_slice(f);
            v.extend_from_slice(post);
            args(&v)
        };

        // Options before, between and after the files.
        let mut mid = vec![files[0], "--out", "k.json"];
        mid.extend_from_slice(&files[1..]);
        let o = parse_recover_args(&args(&mid)).unwrap();
        assert_eq!(o.out.as_deref(), Some("k.json"));
        assert_eq!(o.shares, args(&files));
        let o = parse_recover_args(&with(&["--out=k.json"], &[], &files)).unwrap();
        assert_eq!(o.out.as_deref(), Some("k.json"));
        let pk = keypair_pubkey(&keypair(1)).unwrap();
        let o = parse_recover_args(&with(&[], &[&format!("--expect-pubkey={pk}")], &files)).unwrap();
        assert_eq!(o.expect_pubkey.as_deref(), Some(pk.as_str()));

        // Missing values, and an option taken as another option's value.
        assert!(parse_recover_args(&with(&[], &["--out"], &files)).is_err());
        assert!(parse_recover_args(&with(&["--out", "--expect-pubkey", "x"], &[], &files)).is_err());
        assert!(parse_recover_args(&with(&["--out", "--allow-non-keypair"], &[], &more)).is_err());

        // `--` ends options.
        let mut dashed = vec!["--", "-a", "--out"];
        dashed.extend_from_slice(&files[2..]);
        let o = parse_recover_args(&args(&dashed)).unwrap();
        assert_eq!(o.shares.len(), M);
        assert_eq!(o.out, None);

        // Unknown options, too few files, repeats, a bad public key.
        assert!(parse_recover_args(&with(&["--frobnicate"], &[], &files)).is_err());
        assert!(parse_recover_args(&args(&files[..M - 1])).is_err());
        assert!(parse_recover_args(&with(&["--out", "x", "--out", "y"], &[], &files)).is_err());
        assert!(parse_recover_args(&with(&["--expect-pubkey", "nope"], &[], &files)).is_err());

        // --allow-non-keypair needs more than M shares and excludes --expect-pubkey.
        assert!(parse_recover_args(&with(&["--allow-non-keypair"], &[], &files)).is_err());
        assert!(parse_recover_args(&with(&["--allow-non-keypair"], &[], &more)).is_ok());
        assert!(parse_recover_args(&with(&["--allow-non-keypair", "--expect-pubkey", &pk], &[], &more)).is_err());
    }

    #[test]
    fn combinations_and_counts() {
        assert_eq!(combinations(3, 2), vec![vec![0, 1], vec![0, 2], vec![1, 2]]);
        assert_eq!(subset_count(3, 2), 3);
        assert_eq!(subset_count(255, 2), 32385);
        assert_eq!(subset_count(255, 127), usize::MAX);
        assert_eq!(combinations(2, 3), Vec::<Vec<usize>>::new());
    }

    #[test]
    fn out_file_is_new_and_private() {
        let dir = env::temp_dir().join(format!(
            "shamir-split-test-{}-{:?}",
            std::process::id(),
            std::thread::current().id()
        ));
        fs::create_dir_all(&dir).unwrap();
        let path = dir.join("kp.json");
        let _ = fs::remove_file(&path);
        write_new_private_file(&path, b"[1]").unwrap();
        assert!(write_new_private_file(&path, b"[2]").is_err(), "must not overwrite");
        assert_eq!(fs::read(&path).unwrap(), b"[1]");
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            assert_eq!(fs::metadata(&path).unwrap().permissions().mode() & 0o777, 0o600);
        }
        let big = dir.join("big");
        fs::write(&big, vec![b'a'; MAX_INPUT_FILE + 1]).unwrap();
        assert!(read_small_file(&big).is_err());
        fs::remove_dir_all(&dir).unwrap();
    }
}
