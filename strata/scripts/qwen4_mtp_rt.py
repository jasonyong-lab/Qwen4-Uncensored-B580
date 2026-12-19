"""qwen4_mtp_rt.py - the MTP draft layer's runtime files for Qwen4-35B-A3B (q4_lite),
straight from blk.40 of the main GGUF.

The engine's MtpDrafter (engine/sycl/src/core/mtp.cpp) reads:

    dense.txt   name kind rows cols offset bytes     (kind = q8_0 | bf16 | f32, 256-byte alignment)
    dense.bin
    experts.bin 256 experts in the S2 Q2_0 blob layout (gate/up rows interleaved, then down;
                codes planes then fp16 scale planes) - the loader uses cpu::BLOB for this geometry
                (884,736 bytes), so native expert formats are NOT read here.

This tool maps blk.40's tensors onto the drafter's vLLM-style names:

    pre_fc_norm_embedding/hidden   <- nextn.enorm / nextn.hnorm        (f32, +1 by default)
    fc_embedding / fc_hidden       <- nextn.eh_proj, split on its input axis
    self_attn.{q,k,v,o}_proj       <- attn_q (q|gate), attn_k, attn_v, attn_output
    self_attn.{q,k}_norm           <- attn_{q,k}_norm                  (f32)
    {attn,mlp}_hyper_connection.*  <- hc_{attn,ffn}_{norm,down,inject,up}
    hyper_connection_mixer.*       <- nextn.hc_head_{norm,down,up}
    mlp.gate                       <- ffn_gate_inp
    mlp.shared_expert_gate         <- ffn_gate_inp_shexp
    mlp.shared_expert.{gate,up,down}_proj <- ffn_{gate,up,down}_shexp
    experts.bin                    <- ffn_{gate,up,down}_exps (Q5_K -> Q2_0)

    python qwen4_mtp_rt.py --gguf <shard1.gguf> --out qwen4-mtp-rt [--no-gemma-prefc]
"""
from __future__ import annotations
import argparse
import struct
import sys
from pathlib import Path

import numpy as np

HERE = Path(__file__).resolve().parent
sys.path.insert(0, str(HERE))
import qwen4_split_dense as Q  # read_header

QK_K = 256


def bf16_bytes(f: np.ndarray) -> bytes:
    u = np.ascontiguousarray(f, dtype=np.float32).view(np.uint32).astype(np.uint64)
    u = (u + 0x7FFF + ((u >> 16) & 1)) & 0xFFFFFFFF
    return (u >> 16).astype(np.uint16).tobytes()


def q8_0(f: np.ndarray) -> bytes:
    x = np.ascontiguousarray(f, dtype=np.float32).reshape(-1, 32)
    d = np.abs(x).max(axis=1, keepdims=True) / 127.0
    inv = np.where(d > 0, 1.0 / np.where(d > 0, d, 1.0), 0.0)
    q = np.rint(x * inv).astype(np.int8)
    out = np.empty((x.shape[0], 34), dtype=np.uint8)
    out[:, :2] = d.astype(np.float16).view(np.uint8).reshape(-1, 2)
    out[:, 2:] = q.view(np.uint8)
    return out.tobytes()


def q2_0(f: np.ndarray) -> np.ndarray:
    """[..., n] float32 -> (blocks, 18) Q2_0 blocks (fp16 d, 16 bytes of 2-bit codes)."""
    x = np.ascontiguousarray(f, dtype=np.float32).reshape(-1, 64)
    amax = np.abs(x).max(axis=1, keepdims=True)
    best_err = np.full((x.shape[0], 1), np.inf, dtype=np.float32)
    best_d = np.zeros_like(amax)
    for fac in np.linspace(0.5, 1.0, 17, dtype=np.float32):
        d = amax * fac
        inv = np.where(d > 0, 1.0 / np.where(d > 0, d, 1.0), 0.0)
        q = np.clip(np.rint(x * inv), -1, 2)
        err = ((q * d - x) ** 2).sum(axis=1, keepdims=True)
        better = err < best_err
        best_err = np.where(better, err, best_err)
        best_d = np.where(better, d, best_d)
    d16 = best_d.astype(np.float16)
    d = d16.astype(np.float32)
    inv = np.where(d > 0, 1.0 / np.where(d > 0, d, 1.0), 0.0)
    codes = (np.clip(np.rint(x * inv), -1, 2) + 1).astype(np.uint8)
    c = codes.reshape(-1, 16, 4)
    packed = (c[:, :, 0] | (c[:, :, 1] << 2) | (c[:, :, 2] << 4) | (c[:, :, 3] << 6)).astype(np.uint8)
    out = np.empty((x.shape[0], 18), dtype=np.uint8)
    out[:, :2] = d16.view(np.uint8).reshape(-1, 2)
    out[:, 2:] = packed
    return out


def get_scale_min_k4(j, q):
    # q: (rows, blocks, 12)
    if j < 4:
        return q[:, :, j] & 63, q[:, :, j + 4] & 63
    return ((q[:, :, j + 4] & 0xF) | ((q[:, :, j - 4] >> 6) << 4),
            (q[:, :, j + 4] >> 4) | ((q[:, :, j] >> 6) << 4))


def dequant_q5_k(raw: np.ndarray, rows: int, ne0: int) -> np.ndarray:
    """raw: (rows*ne0/256, 176) uint8 -> f32 (rows, ne0)."""
    nb = ne0 // QK_K
    b = raw.reshape(rows, nb, 176)
    d = b[:, :, 0:2].copy().view(np.float16).astype(np.float32)[:, :, 0]
    dmin = b[:, :, 2:4].copy().view(np.float16).astype(np.float32)[:, :, 0]
    scales = b[:, :, 4:16]
    qh = b[:, :, 16:48]
    qs = b[:, :, 48:176].reshape(rows, nb, 4, 32)
    out = np.empty((rows, nb, QK_K), dtype=np.float32)
    for j in range(4):
        sc0, m0 = get_scale_min_k4(2 * j, scales)
        sc1, m1 = get_scale_min_k4(2 * j + 1, scales)
        u1 = 1 << (2 * j)
        u2 = 2 << (2 * j)
        ql = qs[:, :, j, :]
        lo = (ql & 0xF) + np.where(qh & u1, 16, 0)
        hi = (ql >> 4) + np.where(qh & u2, 16, 0)
        out[:, :, j * 64: j * 64 + 32] = d[:, :, None] * sc0[:, :, None] * lo - dmin[:, :, None] * m0[:, :, None]
        out[:, :, j * 64 + 32: j * 64 + 64] = d[:, :, None] * sc1[:, :, None] * hi - dmin[:, :, None] * m1[:, :, None]
    return out.reshape(rows, ne0)


class Gguf:
    def __init__(self, path):
        self.path = path
        v, nk, kv, meta, tensors, ds, al, ent = Q.read_header(path)
        self.meta, self.tensors, self.data_start = meta, {t["name"]: t for t in tensors}, ds

    def raw(self, name):
        t = self.tensors[name]
        ne0 = t["dims"][0]
        rows = int(np.prod(t["dims"][1:])) if len(t["dims"]) > 1 else 1
        blk, bb = Q.BLOCK[t["type"]]
        nbytes = (ne0 // blk * bb) * rows
        with open(self.path, "rb") as f:
            f.seek(self.data_start + t["off"])
            raw = f.read(nbytes)
            if len(raw) != nbytes:
                raise EOFError(f"{name}: short read")
            return t, np.frombuffer(raw, dtype=np.uint8)

    def f32(self, name, plus_one=False):
        t, raw = self.raw(name)
        ne0 = t["dims"][0]
        rows = int(np.prod(t["dims"][1:])) if len(t["dims"]) > 1 else 1
        if t["type"] == 0:
            a = raw.view(np.float32).reshape(rows, ne0).copy()
        elif t["type"] == 30:
            a = (raw.view(np.uint16).astype(np.uint32) << 16).view(np.float32).reshape(rows, ne0).copy()
        elif t["type"] == 13:
            a = dequant_q5_k(raw, rows, ne0)
        else:
            raise SystemExit(f"{name}: type {t['type']} not handled")
        return a + (1.0 if plus_one else 0.0)

    def q5k_rows(self, name, expert, nrows):
        t, raw = self.raw(name)
        ne0 = t["dims"][0]
        rb = ne0 // QK_K * 176
        part = raw[expert * nrows * rb:(expert + 1) * nrows * rb]
        return dequant_q5_k(part, nrows, ne0)


def main():
    ap = argparse.ArgumentParser()
    ap.add_argument("--gguf", required=True)
    ap.add_argument("--out", required=True)
    ap.add_argument("--no-gemma-prefc", action="store_true",
                    help="store pre_fc_norm_{embedding,hidden} as-is instead of w+1")
    ap.add_argument("--native-experts", action="store_true",
                    help="write raw GGUF expert blocks + experts.txt instead of Q2_0 S2 blobs")
    ap.add_argument("--skip-experts", action="store_true", help="dense only (fast, for a sanity check)")
    a = ap.parse_args()
    out = Path(a.out)
    out.mkdir(parents=True, exist_ok=True)
    g = Gguf(a.gguf)
    m = g.meta
    N = m["qwen4exp.embedding_length"]
    FF = m["qwen4exp.expert_feed_forward_length"]
    NE = m["qwen4exp.expert_count"]
    HC = m["qwen4exp.hyper_connection.count"]
    HCLR = m["qwen4exp.hyper_connection.low_rank"]
    NH = m["qwen4exp.attention.head_count"]
    NKV = m["qwen4exp.attention.head_count_kv"]
    HD = m["qwen4exp.attention.key_length"]
    prefc = 0.0 if a.no_gemma_prefc else 1.0

    dense = []   # (name, kind, rows, cols, bytes)

    def add(name, kind, rows, cols, raw):
        dense.append((name, kind, rows, cols, raw))

    # fc: eh_proj rows are outputs, its 2N input axis splits into embedding | hidden
    eh = g.f32("blk.40.nextn.eh_proj.weight")          # (N, 2N)
    add("fc_embedding.weight", "q8_0", N, N, q8_0(eh[:, :N]))
    add("fc_hidden.weight", "q8_0", N, N, q8_0(eh[:, N:]))
    add("pre_fc_norm_embedding.weight", "f32", 1, N, g.f32("blk.40.nextn.enorm.weight", prefc).tobytes())
    add("pre_fc_norm_hidden.weight", "f32", 1, N * HC, g.f32("blk.40.nextn.hnorm.weight", prefc).tobytes())

    # attention
    for tgt, src in (("self_attn.q_proj", "blk.40.attn_q.weight"), ("self_attn.k_proj", "blk.40.attn_k.weight"),
                     ("self_attn.v_proj", "blk.40.attn_v.weight"), ("self_attn.o_proj", "blk.40.attn_output.weight")):
        f = g.f32(src)
        add(tgt + ".weight", "q8_0", f.shape[0], f.shape[1], q8_0(f))
    add("self_attn.q_norm.weight", "f32", 1, HD, g.f32("blk.40.attn_q_norm.weight").tobytes())
    add("self_attn.k_norm.weight", "f32", 1, HD, g.f32("blk.40.attn_k_norm.weight").tobytes())

    # hyper connections: the fused down|inject is split on its row axis
    for tgt, src in (("attn_hyper_connection", "hc_attn"), ("mlp_hyper_connection", "hc_ffn")):
        di = g.f32(f"blk.40.{src}_down_inject.weight")   # rows 0..HCLR-1 = down, then the HC inject rows
        add(f"{tgt}.input_mix_weight_down.weight", "bf16", HCLR, di.shape[1], bf16_bytes(di[:HCLR, :]))
        add(f"{tgt}.block_inject_weight.weight", "bf16", HC, di.shape[1], bf16_bytes(di[HCLR:HCLR + HC, :]))
        up = g.f32(f"blk.40.{src}_up.weight")
        add(f"{tgt}.input_mix_weight_up.weight", "bf16", up.shape[0], up.shape[1], bf16_bytes(up))
        add(f"{tgt}.hc_norm.weight", "f32", 1, HC * N, g.f32(f"blk.40.{src}_norm.weight").tobytes())

    hd = g.f32("blk.40.nextn.hc_head_down.weight")
    hu = g.f32("blk.40.nextn.hc_head_up.weight")
    add("hyper_connection_mixer.input_mix_weight_down.weight", "bf16", hd.shape[0], hd.shape[1], bf16_bytes(hd))
    add("hyper_connection_mixer.input_mix_weight_up.weight", "bf16", hu.shape[0], hu.shape[1], bf16_bytes(hu))
    add("hyper_connection_mixer.hc_norm.weight", "f32", 1, HC * N, g.f32("blk.40.nextn.hc_head_norm.weight").tobytes())

    # MoE
    add("mlp.gate.weight", "bf16", NE, N, bf16_bytes(g.f32("blk.40.ffn_gate_inp.weight")))
    add("mlp.shared_expert_gate.weight", "bf16", 1, N, bf16_bytes(g.f32("blk.40.ffn_gate_inp_shexp.weight")))
    for tgt, src in (("gate_proj", "ffn_gate_shexp"), ("up_proj", "ffn_up_shexp"), ("down_proj", "ffn_down_shexp")):
        f = g.f32(f"blk.40.{src}.weight")
        add(f"mlp.shared_expert.{tgt}.weight", "q8_0", f.shape[0], f.shape[1], q8_0(f))

    # ---- dense.bin
    lines, off = [], 0
    with open(out / "dense.bin", "wb") as f:
        for name, kind, rows, cols, raw in dense:
            pad = (-off) % 256
            f.write(b"\0" * pad)
            off += pad
            f.write(raw)
            lines.append(f"{name} {kind} {rows} {cols} {off} {len(raw)}")
            off += len(raw)
    (out / "dense.txt").write_text("\n".join(lines) + "\n", encoding="utf-8")
    print(f"dense.bin {off/2**20:.1f} MiB, {len(lines)} tensors")
    if a.skip_experts:
        return

    exp_meta = out / "experts.txt"
    if a.native_experts:
        tg, g_raw = g.raw("blk.40.ffn_gate_exps.weight")
        tu, u_raw = g.raw("blk.40.ffn_up_exps.weight")
        td, d_raw = g.raw("blk.40.ffn_down_exps.weight")
        assert tg["type"] == tu["type"], (tg["type"], tu["type"])
        gu_type, d_type = int(tg["type"]), int(td["type"])
        gu_blk, gu_bsz = Q.BLOCK[gu_type]
        d_blk, d_bsz = Q.BLOCK[d_type]
        gu_row = (N // gu_blk) * gu_bsz
        d_row = (FF // d_blk) * d_bsz
        g_exp = FF * gu_row
        u_exp = FF * gu_row
        d_exp = N * d_row
        blob_bytes = g_exp + u_exp + d_exp
        with open(out / "experts.bin", "wb") as f:
            for e in range(NE):
                f.write(g_raw[e * g_exp:(e + 1) * g_exp].tobytes())
                f.write(u_raw[e * u_exp:(e + 1) * u_exp].tobytes())
                f.write(d_raw[e * d_exp:(e + 1) * d_exp].tobytes())
        exp_meta.write_text(
            f"format native\n"
            f"gu_type {gu_type}\n"
            f"d_type {d_type}\n"
            f"n_expert {NE}\n"
            f"n_embd {N}\n"
            f"n_ff {FF}\n"
            f"blob_bytes {blob_bytes}\n",
            encoding="utf-8",
        )
        print(f"experts.bin {NE * blob_bytes / 2**20:.1f} MiB (native gu_type={gu_type}, d_type={d_type}, blob {blob_bytes} B)")
        print(f"wrote {out}")
        return

    if exp_meta.exists():
        exp_meta.unlink()

    # ---- experts.bin in the S2 Q2_0 blob layout used by this port's MtpDrafter
    blob = 3 * (N * FF * 18 // 64)
    gu_rows = FF
    d_rows = N
    with open(out / "experts.bin", "wb") as f:
        for e in range(NE):
            gate = g.q5k_rows("blk.40.ffn_gate_exps.weight", e, gu_rows)
            up = g.q5k_rows("blk.40.ffn_up_exps.weight", e, gu_rows)
            down = g.q5k_rows("blk.40.ffn_down_exps.weight", e, d_rows)
            gq = q2_0(gate).reshape(gu_rows, N // 64, 18)
            uq = q2_0(up).reshape(gu_rows, N // 64, 18)
            inter = np.empty((2 * gu_rows, N // 64, 18), dtype=np.uint8)
            inter[0::2] = gq
            inter[1::2] = uq
            dq = q2_0(down).reshape(d_rows, FF // 64, 18)
            parts = [inter[:, :, 2:], dq[:, :, 2:], inter[:, :, :2], dq[:, :, :2]]
            data = b"".join(p.tobytes() for p in parts)
            assert len(data) == blob, (len(data), blob)
            f.write(data)
            if (e + 1) % 32 == 0:
                print(f"  experts {e + 1}/{NE}")
    print(f"experts.bin {NE * blob / 2**20:.1f} MiB (blob {blob} B)")
    print(f"wrote {out}")


if __name__ == "__main__":
    main()
