//! 存档编码：行程编码（RLE）。
//!
//! 世界只有一张 96x96x48 的图，原始 432 KB；地形里全是长串重复（同一列上下几十格
//! 都是石头），所以只做起行编码就压得足够狠，落盘通常几十 KB —— 存 IndexedDB 和
//! 「点导出下载」都够轻。注意 flate2 其实还在依赖树里（macroquad 经 image→png 用着它），
//! 所以不直接调它省的是「自己维护的代码」，不是 wasm 体积——体积结论以实测为准。
//! 顺带一个好处：导出的文件能直接发给别人。

use crate::world::{World, SX, SY, SZ};

const MAGIC: &[u8; 4] = b"MCL1";
/// v3 在 v2 的尾巴上再多一段玩家（位置 3 + 视角 2，f32 小端，定长 20 字节）：
/// 刷新之后人还站在他走到的地方、朝他最后看的方向，而不是每次都在出生点重生。
/// v1/v2 也得读得懂：读者的旧档还在 IndexedDB 里、还有已经下载出去的文件，
/// 升个格式不能把人家读不回来（v1/v2 没有玩家段，读档照旧在出生点起）。
const VERSION: u8 = 3;
const VERSION_INV: u8 = 2;
const VERSION_OLD: u8 = 1;
const MAX_RUN: u64 = 255;

/// 头部：MAGIC(4) + VERSION(1) + seed(4) + raw_len(4) + body_len(4)。
/// 这 17 个字节从 v1 到 v3 一个位置都没动过——页面导入体检只核这一段，
/// 后加的段（v2 的 inv_len、v3 的 player_len）全在 17 之后，老代码核头不受影响。
const HEADER: usize = 21;
const HEADER_OLD: usize = 17;
const HEADER_V3: usize = 25;

/// 玩家段：x, y, z, yaw, pitch，5 个 f32 小端。
const PLAYER_LEN: usize = 20;

/// 世界体素数。raw_len 必须正好等于它，读回来才敢照着它分配内存。
const RAW_LEN: u64 = SX as u64 * SY as u64 * SZ as u64;

/// 行程编码：一串 (count, value)，count 1..=255。超过 255 的长串自动断开。
fn rle_encode(data: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(data.len() / 8 + 16);
    let mut i = 0usize;
    while i < data.len() {
        let v = data[i];
        let mut n = 1u64;
        while i + (n as usize) < data.len() && data[i + (n as usize)] == v && n < MAX_RUN {
            n += 1;
        }
        out.push(n as u8);
        out.push(v);
        i += n as usize;
    }
    out
}

fn rle_decode(data: &[u8], expect_len: usize) -> Option<Vec<u8>> {
    if data.len() % 2 != 0 {
        return None;
    }
    // 别拿 expect_len 直接当容量：它是从文件里读出来的数，wasm32 的 usize 只有 32 位，
    // 一句 with_capacity(4e9) 就能把整个页面顶爆。上限夹一下，真不够 resize 会自己长。
    let mut out = Vec::with_capacity(expect_len.min(1 << 20));
    let mut pairs = data.chunks_exact(2);
    while let Some(p) = pairs.next() {
        let (n, v) = (p[0] as usize, p[1]);
        if n == 0 {
            return None; // count 为 0 一定是坏数据
        }
        // 这里也不能裸加：32 位 usize + 关了溢出检查，越界不会 panic 而是回绕成小数，
        // 于是「超长」这条判据会失效，坏数据就被放过去了。
        let next = match out.len().checked_add(n) {
            Some(v) => v,
            None => return None,
        };
        if next > expect_len {
            return None; // 超长，说明文件被截断或被改坏
        }
        out.resize(next, v);
    }
    if out.len() != expect_len {
        return None;
    }
    Some(out)
}

/// 把世界 + 背包 + 玩家打包成一个可下载的字节流。
/// 背包段是定长字节（见 main.rs 的 inv_bytes），玩家段是 5 个 f32（x, y, z, yaw, pitch）。
pub fn encode(w: &World, inv: &[u8], player: [f32; 5]) -> Vec<u8> {
    let raw = w.take_bytes();
    let body = rle_encode(raw);

    let mut out = Vec::with_capacity(body.len() + inv.len() + HEADER_V3);
    out.extend_from_slice(MAGIC);
    out.push(VERSION);
    out.extend_from_slice(&w.seed.to_le_bytes());
    out.extend_from_slice(&(raw.len() as u32).to_le_bytes());
    out.extend_from_slice(&(body.len() as u32).to_le_bytes());
    out.extend_from_slice(&(inv.len() as u32).to_le_bytes());
    out.extend_from_slice(&(PLAYER_LEN as u32).to_le_bytes());
    out.extend_from_slice(&body);
    out.extend_from_slice(inv);
    for f in player {
        out.extend_from_slice(&f.to_bits().to_le_bytes());
    }
    out
}

#[derive(Debug)]
pub enum LoadError {
    BadFormat,
    WrongSize,
}

/// 解包。坏数据一律返回 Err，让调用方回落到「按 seed 新建世界」。
/// 返回 (种子, 世界字节, 背包段, 玩家段)；v1 没有背包段也没有玩家段，给 None。
/// 玩家段只核结构（长度正好 20），数值合理性（在不在世界上、是不是有限数）
/// 由调用方判——宁可回到出生点，也别把一个能读的存档整个判死。
pub fn decode(
    bytes: &[u8],
) -> Result<(u32, Vec<u8>, Option<Vec<u8>>, Option<[f32; 5]>), LoadError> {
    if bytes.len() < HEADER_OLD || &bytes[0..4] != MAGIC {
        return Err(LoadError::BadFormat);
    }
    let has_inv = matches!(bytes[4], VERSION | VERSION_INV);
    let is_v3 = bytes[4] == VERSION;
    if !has_inv && bytes[4] != VERSION_OLD {
        return Err(LoadError::BadFormat);
    }
    let header = if is_v3 {
        HEADER_V3
    } else if has_inv {
        HEADER
    } else {
        HEADER_OLD
    };
    if bytes.len() < header {
        return Err(LoadError::BadFormat);
    }
    let seed = u32::from_le_bytes([bytes[5], bytes[6], bytes[7], bytes[8]]);
    // 长度全部在 u64 上算完再比。wasm32 的 usize 是 32 位、release 又关了溢出检查：
    // body_len 是 0xFFFFFFFF 时「17 + body_len」回绕成 16，检查被放行，
    // 紧接着那个切片 bytes[17..17+body_len] 就从 17 越到 16 → panic。
    // panic=abort 的 wasm 里那就是 trap：主循环连一帧都不续，画面冻住，刷新还冻。
    let raw_len = u32::from_le_bytes([bytes[9], bytes[10], bytes[11], bytes[12]]) as u64;
    let body_len = u32::from_le_bytes([bytes[13], bytes[14], bytes[15], bytes[16]]) as u64;
    // 背包段就 110 字节，先夹个宽上限：有人手改文件把 inv_len 写成 40 亿，
    // 后面那个切片就直接越界了。
    let inv_len = if has_inv {
        let n = u32::from_le_bytes([bytes[17], bytes[18], bytes[19], bytes[20]]) as u64;
        if n > 4096 {
            return Err(LoadError::BadFormat);
        }
        n
    } else {
        0
    };
    // 玩家段是定长 20：不是这个长度就是被改坏的档（v3 只写过 20 这一种）。
    let player_len = if is_v3 {
        let n = u32::from_le_bytes([bytes[21], bytes[22], bytes[23], bytes[24]]) as u64;
        if n != PLAYER_LEN as u64 {
            return Err(LoadError::BadFormat);
        }
        n
    } else {
        0
    };
    let total = (header as u64)
        .checked_add(body_len)
        .and_then(|t| t.checked_add(inv_len))
        .and_then(|t| t.checked_add(player_len))
        .ok_or(LoadError::BadFormat)?;
    if (bytes.len() as u64) < total {
        return Err(LoadError::BadFormat);
    }
    let body_len = body_len as usize; // 到这儿 body_len <= bytes.len() - header，截断是安全的

    // raw_len 也必须核：它是 rle_decode 的期望长度（以前完全没查）。
    // 核成「正好等于体素数」之后，expect_len 就不可能是几十亿，with_capacity 那条风险也一并没了。
    if raw_len != RAW_LEN {
        return Err(LoadError::WrongSize);
    }
    let raw = rle_decode(&bytes[header..header + body_len], raw_len as usize)
        .ok_or(LoadError::WrongSize)?;
    let inv = if has_inv {
        Some(bytes[header + body_len..header + body_len + inv_len as usize].to_vec())
    } else {
        None
    };
    let player = if is_v3 {
        let p = &bytes[header + body_len + inv_len as usize..total as usize];
        Some([
            f32::from_bits(u32::from_le_bytes([p[0], p[1], p[2], p[3]])),
            f32::from_bits(u32::from_le_bytes([p[4], p[5], p[6], p[7]])),
            f32::from_bits(u32::from_le_bytes([p[8], p[9], p[10], p[11]])),
            f32::from_bits(u32::from_le_bytes([p[12], p[13], p[14], p[15]])),
            f32::from_bits(u32::from_le_bytes([p[16], p[17], p[18], p[19]])),
        ])
    } else {
        None
    };
    Ok((seed, raw, inv, player))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::blocks as b;

    #[test]
    fn 存一遍再读回来必须一模一样() {
        let w = World::new(20261117);
        let pose = [52.5, 19.0, 37.5, 0.6, -0.15];
        let bytes = encode(&w, b"\x01\x00", pose);
        let (seed, raw, _, saved_pose) = decode(&bytes).expect("自己存的该能读回来");
        assert_eq!(seed, w.seed);
        assert_eq!(raw, w.take_bytes());
        assert_eq!(saved_pose, Some(pose), "玩家段得按位原样回来");
    }

    #[test]
    fn v3的玩家段长度不对必须报错() {
        let w = World::new(555);
        let mut b = encode(&w, b"", [1.0, 2.0, 3.0, 0.5, 0.25]);
        b[21..25].copy_from_slice(&24u32.to_le_bytes()); // 吹大
        assert!(matches!(decode(&b), Err(LoadError::BadFormat)), "player_len 吹大该报错");
        b[21..25].copy_from_slice(&16u32.to_le_bytes()); // 削短
        assert!(matches!(decode(&b), Err(LoadError::BadFormat)), "player_len 削短该报错");
    }

    #[test]
    fn 玩家段里的数可以离谱由调用方判() {
        // decode 只核结构：NaN 的位置照解出来，让主循环那边决定回不回出生点
        let w = World::new(556);
        let b = encode(&w, b"", [f32::NAN, 2.0, 3.0, 0.0, 0.0]);
        let (_, _, _, p) = decode(&b).unwrap();
        assert!(p.is_some() && !p.unwrap()[0].is_finite());
    }

    #[test]
    fn v2的档读回来没有玩家段() {
        // 拿 v3 的结果手工削成 v2：版本改 2、砍掉 player_len 字段和玩家段
        let w = World::new(601);
        let pose = [10.0, 20.0, 30.0, 1.0, -0.5];
        let v3 = encode(&w, b"", pose);
        let body_len = u32::from_le_bytes([v3[13], v3[14], v3[15], v3[16]]) as usize;
        let inv_len = u32::from_le_bytes([v3[17], v3[18], v3[19], v3[20]]) as usize;
        let mut v2 = Vec::new();
        v2.extend_from_slice(&v3[0..4]);
        v2.push(VERSION_INV);
        v2.extend_from_slice(&v3[5..21]); // seed, raw_len, body_len, inv_len 位置全没动
        v2.extend_from_slice(&v3[HEADER_V3..HEADER_V3 + body_len + inv_len]); // body + inv，不含玩家段
        let (_, _, inv, p) = decode(&v2).expect("v2 档必须还能读");
        assert_eq!(inv, Some(Vec::new()));
        assert_eq!(p, None, "v2 没有玩家段");
    }

    #[test]
    fn 存档体积要小到能当附件发() {
        let w = World::new(7);
        let bytes = encode(&w, b"", [0.0; 5]);
        let raw = w.take_bytes().len();
        assert!(
            bytes.len() * 8 < raw,
            "压缩得不够狠：{} -> {}",
            raw,
            bytes.len()
        );
    }

    #[test]
    fn 坏数据必须报错而不是崩或读到错图() {
        assert!(matches!(decode(b"nope"), Err(LoadError::BadFormat)));
        assert!(matches!(decode(&[]), Err(LoadError::BadFormat)));

        let w = World::new(9);
        let mut good = encode(&w, b"", [0.0; 5]);
        good.truncate(good.len() - 5); // 截断
        assert!(decode(&good).is_err(), "截断的文件该报错");

        let mut w2 = World::new(9);
        w2.set(10, 10, 10, b::LAMP);
        let bytes = encode(&w2, b"abc", [1.0; 5]);
        let (seed, raw, inv, _) = decode(&bytes).unwrap();
        assert_eq!(inv.as_deref(), Some(&b"abc"[..]), "背包段得原样回来");
        assert_eq!(seed, w2.seed);
        assert_eq!(raw, w2.take_bytes());

        // body_len 写成 u32 最大值：32 位 usize 上「17 + body_len」回绕成 16，
        // 那条长度检查被放行，接着的切片 [17..16] 直接 panic（wasm 里就是整个彩蛋掐死）。
        let mut wrap = Vec::new();
        wrap.extend_from_slice(MAGIC);
        wrap.push(VERSION);
        wrap.extend_from_slice(&1234u32.to_le_bytes());
        wrap.extend_from_slice(&(RAW_LEN as u32).to_le_bytes());
        wrap.extend_from_slice(&[0xFF, 0xFF, 0xFF, 0xFF]);
        wrap.extend_from_slice(&[1, 2, 3]);
        assert!(
            matches!(decode(&wrap), Err(LoadError::BadFormat)),
            "body_len 回绕该报错，不该 panic"
        );

        // raw_len 被改坏：它是 rle_decode 的期望长度，也决定 with_capacity 的量。
        let mut bad_raw = encode(&w, b"", [0.0; 5]);
        bad_raw[9..13].copy_from_slice(&((RAW_LEN as u32) ^ 0xFFFF_FFFF).to_le_bytes());
        assert!(
            matches!(decode(&bad_raw), Err(LoadError::WrongSize)),
            "raw_len 不对时必须报错，不能照着它分配内存"
        );
    }

    #[test]
    fn v1的老档还得读得懂而且没有背包段() {
        // 拿 v3 的结果手工削成 v1 头部：MCL1 + 版本 1 + 长度字段里没有 inv_len/player_len
        let w = World::new(4242);
        let v3 = encode(&w, b"", [0.0; 5]);
        let body_len = usize::try_from(u32::from_le_bytes([v3[13], v3[14], v3[15], v3[16]])).unwrap();
        let mut v1 = Vec::new();
        v1.extend_from_slice(MAGIC);
        v1.push(VERSION_OLD);
        v1.extend_from_slice(&v3[5..9]);
        v1.extend_from_slice(&v3[9..17]);
        v1.extend_from_slice(&v3[HEADER_V3..HEADER_V3 + body_len]);
        let (seed, raw, inv, player) = decode(&v1).expect("v1 档必须还能读，读者的旧档就是这个");
        assert_eq!(seed, w.seed);
        assert_eq!(raw, w.take_bytes());
        assert_eq!(inv, None, "v1 没有背包段");
        assert_eq!(player, None, "v1 没有玩家段");
    }

    #[test]
    fn 背包段长度被吹大时必须报错不能越界() {
        let w = World::new(77);
        let mut b = encode(&w, &[3u8; 110], [0.0; 5]);
        b[17..21].copy_from_slice(&60_000u32.to_le_bytes()); // 比整份文件还长
        assert!(matches!(decode(&b), Err(LoadError::BadFormat)), "inv_len 吹大该报错");
        b[17..21].copy_from_slice(&0xFFFF_FFFFu32.to_le_bytes());
        assert!(matches!(decode(&b), Err(LoadError::BadFormat)), "inv_len 回绕该报错");
    }

    #[test]
    fn rle_往返对拍随机器数据也必须成立() {
        // 造一串有长有短的随机-ish 数据，覆盖 255 断开那条路径。
        let mut data = Vec::new();
        let mut x = 12345u32;
        for _ in 0..400 {
            x = x.wrapping_mul(1664525).wrapping_add(1013904223);
            let v = ((x >> 24) & 7) as u8;
            let n = ((x >> 12) % 400) as usize;
            data.resize(data.len() + n, v);
        }
        let enc = rle_encode(&data);
        let dec = rle_decode(&enc, data.len()).expect("对拍该成功");
        assert_eq!(dec, data);
        assert!(rle_decode(&enc, data.len() + 1).is_none(), "期望长度不对时报错");
    }
}
