"""qwen4_split_dense.py - bridge Unsloth's merged Qwen4 tensors to Strata's split layout.

The Qwen4-35B-A3B GGUF (Unsloth, current llama.cpp converter) merges three pairs of
projections that Strata/qwen4exp still names separately:

    blk.N.hc_attn_down_inject.weight  [hc_dim, hc_lr + hc]   = hc_attn_down | hc_attn_inject
    blk.N.hc_ffn_down_inject.weight   [hc_dim, hc_lr + hc]   = hc_ffn_down  | hc_ffn_inject
    blk.N.attn_qkv_gate.weight        [n_embd, conv + value] = attn_qkv     | attn_gate
    blk.N.ssm_beta_alpha.weight       [n_embd, 2 * n_v]      = ssm_beta     | ssm_alpha

llama.cpp's model loader accepts either form (create_merged) and views the rows; Strata
does not.  This tool writes a sidecar GGUF that holds only the split tensors (Q8_0 row
ranges copied byte for byte - no requantisation), and derives a pack whose index.txt lists
them by the split names.  The main shard, experts.bin and dense.bin are untouched.

    python qwen4_split_dense.py gguf  --shard1 <shard1.gguf> --out <split-dense.gguf>
    python qwen4_split_dense.py pack  --pack <pack-dir> --out <pack-split-dir>

Run the engine with the sidecar added as a native dense shard:

    --native <shard1> --native-dense-gguf <shard1> --native-dense-gguf <split-dense.gguf>
"""
from __future__ import annotations
import argparse
import os
import pathlib
import shutil
import struct
import sys

ALIGN = 32

# ggml type -> (block elements, block bytes)
BLOCK = {0: (1, 4), 1: (1, 2), 2: (32, 18), 3: (32, 20), 6: (32, 22), 7: (32, 24), 8: (32, 34),
         9: (32, 36), 10: (256, 84), 11: (256, 110), 12: (256, 144), 13: (256, 176), 14: (256, 210),
         15: (256, 292), 16: (256, 66), 17: (256, 74), 18: (256, 98), 19: (256, 50), 20: (32, 18),
         21: (256, 110), 22: (256, 82), 23: (256, 136), 24: (1, 1), 25: (1, 1), 26: (1, 4), 27: (1, 8),
         28: (1, 8), 29: (256, 56), 30: (1, 2), 34: (256, 54), 35: (256, 66), 36: (256, 74),
         37: (256, 82), 38: (256, 110), 39: (256, 144)}

T_STRING, T_ARRAY = 8, 9
T_U32, T_I32, T_F32, T_BOOL = 4, 5, 6, 7
T_U64, T_I64, T_F64 = 10, 11, 12


class Reader:
    def __init__(self, f):
        self.f = f

    def raw(self, n):
        b = self.f.read(n)
        if len(b) != n:
            raise EOFError("short read")
        return b

    def u32(self):
        return struct.unpack("<I", self.raw(4))[0]

    def u64(self):
        return struct.unpack("<Q", self.raw(8))[0]

    def string(self):
        n = self.u64()
        return self.raw(n)

    def value(self, t):
        if t in (0, 1): return self.raw(1)
        if t in (2, 3): return self.raw(2)
        if t in (4, 5, 6): return self.raw(4)
        if t == T_BOOL: return self.raw(1)
        if t == T_STRING: return self.string()
        if t in (10, 11, 12): return self.raw(8)
        if t == T_ARRAY:
            at = self.u32()
            n = self.u64()
            for _ in range(n):
                self.value(at)
            return None
        raise ValueError(f"gguf type {t}")


def read_header(path):
    """Returns (version, n_kv, kv_bytes, numbers, tensors, data_start, align, kv_entries)."""
    with open(path, "rb") as f:
        r = Reader(f)
        if r.raw(4) != b"GGUF":
            raise SystemExit(f"{path}: not a GGUF")
        version = struct.unpack("<I", r.raw(4))[0]
        n_tensors = struct.unpack("<Q", r.raw(8))[0]
        n_kv = struct.unpack("<Q", r.raw(8))[0]
        kv_start = 24
        numbers = {}
        kv_entries = []
        for _ in range(n_kv):
            start = f.tell()
            key = r.string().decode("utf-8", "replace")
            t = r.u32()
            value_pos = f.tell()
            if t == T_ARRAY:
                r.value(t)
            else:
                v = r.value(t)
                if t in (0, 1, 2, 3, 4, 5, 10, 11):
                    numbers[key] = int.from_bytes(v, "little", signed=t in (1, 3, 5, 11))
                elif t == T_F32:
                    numbers[key] = struct.unpack("<f", v)[0]
            kv_entries.append({"key": key, "type": t, "start": start, "end": f.tell(), "value_pos": value_pos})
        kv_end = f.tell()
        tensors = []
        for _ in range(n_tensors):
            name = r.string().decode("utf-8", "replace")
            nd = r.u32()
            dims = tuple(r.u64() for _ in range(nd))
            ty = r.u32()
            off = r.u64()
            tensors.append({"name": name, "dims": dims, "type": ty, "off": off})
        infos_end = f.tell()
        align = int(numbers.get("general.alignment", ALIGN))
        data_start = (infos_end + align - 1) // align * align
    with open(path, "rb") as f:
        f.seek(kv_start)
        kv_bytes = f.read(kv_end - kv_start)
        if len(kv_bytes) != kv_end - kv_start:
            raise EOFError(f"{path}: short read in KV block")
    return version, n_kv, kv_bytes, numbers, tensors, data_start, align, kv_entries


def row_bytes(t, ne0):
    bs, bb = BLOCK[t]
    if ne0 % bs:
        raise SystemExit(f"type {t}: {ne0} is not a multiple of {bs}")
    return ne0 // bs * bb


def split_plan(name, dims, meta):
    """-> [(new_name, row_lo, row_hi)] or None."""
    if len(dims) < 2:
        return None
    n_embd = meta["qwen4exp.embedding_length"]
    state = meta["qwen4exp.ssm.state_size"]
    group = meta["qwen4exp.ssm.group_count"]
    dt = meta["qwen4exp.ssm.time_step_rank"]
    hc = meta["qwen4exp.hyper_connection.count"]
    hc_lr = meta["qwen4exp.hyper_connection.low_rank"]
    conv = 2 * state * group + state * dt
    value = state * dt
    ne0, ne1 = dims[0], dims[1]
    if name.endswith(".hc_attn_down_inject.weight") or name.endswith(".hc_ffn_down_inject.weight"):
        assert (ne0, ne1) == (hc * n_embd, hc_lr + hc), (name, dims)
        return [(name.replace("_down_inject", "_down"), 0, hc_lr),
                (name.replace("_down_inject", "_inject"), hc_lr, hc_lr + hc)]
    if name.endswith(".attn_qkv_gate.weight"):
        assert (ne0, ne1) == (n_embd, conv + value), (name, dims)
        return [(name.replace("_qkv_gate", "_qkv"), 0, conv),
                (name.replace("_qkv_gate", "_gate"), conv, conv + value)]
    if name.endswith(".ssm_beta_alpha.weight"):
        assert (ne0, ne1) == (n_embd, 2 * dt), (name, dims)
        return [(name.replace("_beta_alpha", "_beta"), 0, dt),
                (name.replace("_beta_alpha", "_alpha"), dt, 2 * dt)]
    return None


def write_sidecar(shard1, out):
    version, n_kv, kv_bytes, meta, tensors, data_start, align, kv_entries = read_header(shard1)
    # The sidecar is an EXTRA shard of the same model for NativeDense: it must not carry
    # general.architecture (or it is taken for shard 0 again), and its split.no must be a free
    # number under the first shard's split.count (shard1 = 0, the PLE shard = 1, so 2 would be
    # free - but the model declares 2 shards, so use 1 only when the PLE shard is table-only,
    # which it is; NativeDense never sees the PLE file).
    kv_start = kv_entries[0]["start"] if kv_entries else 24
    kv_end = kv_entries[-1]["end"] if kv_entries else 24
    with open(shard1, "rb") as f:
        f.seek(kv_start)
        orig = f.read(kv_end - kv_start)
        if len(orig) != kv_end - kv_start:
            raise EOFError(f"{shard1}: short read in KV block")
    parts = []
    for e in kv_entries:
        if e["key"] == "general.architecture":
            continue
        chunk = bytearray(orig[e["start"] - kv_start: e["end"] - kv_start])
        if e["key"] == "split.no":
            struct.pack_into("<H", chunk, e["value_pos"] - e["start"], 1)
        parts.append(bytes(chunk))
    kv_out = b"".join(parts)
    n_kv_out = len(parts)
    out_tensors = []   # (name, dims, type, src_off, nbytes)
    n_split = 0
    for t in tensors:
        plan = split_plan(t["name"], t["dims"], meta)
        if plan is None:
            continue
        rb = row_bytes(t["type"], t["dims"][0])
        base = data_start + t["off"]
        for new_name, lo, hi in plan:
            out_tensors.append((new_name, (t["dims"][0], hi - lo), t["type"], base + lo * rb, (hi - lo) * rb))
        n_split += 1
    if not out_tensors:
        raise SystemExit("no merged tensors found: is this the Unsloth Qwen4 GGUF?")
    print(f"merged tensors split: {n_split}; split tensors written: {len(out_tensors)}")

    offsets, at = [], 0
    for _name, _dims, _ty, _src, nbytes in out_tensors:
        at = (at + align - 1) // align * align
        offsets.append(at)
        at += nbytes
    total = at

    tmp = str(out) + ".tmp"
    with open(shard1, "rb") as src, open(tmp, "wb") as dst:
        dst.write(b"GGUF")
        dst.write(struct.pack("<I", version))
        dst.write(struct.pack("<Q", len(out_tensors)))
        dst.write(struct.pack("<Q", n_kv_out))
        dst.write(kv_out)
        for (name, dims, ty, _src, _nbytes), off in zip(out_tensors, offsets):
            raw = name.encode("utf-8")
            dst.write(struct.pack("<Q", len(raw)))
            dst.write(raw)
            dst.write(struct.pack("<I", len(dims)))
            for d in dims:
                dst.write(struct.pack("<Q", d))
            dst.write(struct.pack("<I", ty))
            dst.write(struct.pack("<Q", off))
        pos = dst.tell()
        dst.write(b"\0" * ((align - pos % align) % align))

        copybuf = bytearray(16 << 20)
        done = 0
        for name, _dims, _ty, src_off, nbytes in out_tensors:
            src.seek(src_off)
            left = nbytes
            while left:
                piece = src.readinto(memoryview(copybuf)[:min(left, len(copybuf))])
                if not piece:
                    raise EOFError(f"{name}: short read")
                dst.write(memoryview(copybuf)[:piece])
                left -= piece
                done += piece
                if done % (256 << 20) < piece:
                    print(f"  {done / 2**30:.2f} / {total / 2**30:.2f} GiB")
    os.replace(tmp, out)
    print(f"wrote {out} ({os.path.getsize(out) / 2**30:.2f} GiB)")
    return out_tensors


def patch_pack(pack, out):
    pack, out = pathlib.Path(pack), pathlib.Path(out)
    out.mkdir(parents=True, exist_ok=True)
    for p in pack.iterdir():
        if p.name == "index.txt":
            continue
        q = out / p.name
        if q.exists():
            shutil.rmtree(q) if q.is_dir() else q.unlink()
        if p.is_dir():
            shutil.copytree(p, q)
        else:
            try:
                os.link(p, q)
            except OSError:
                shutil.copy2(p, q)

    lines = (pack / "index.txt").read_text(encoding="utf-8").splitlines()
    header = [l for l in lines if l.startswith("#")]
    rows = [l for l in lines if l and not l.startswith("#")]
    align, pool = 64, "0"
    for h in header:
        if h.startswith("# align"):
            parts = h.split()
            align, pool = parts[2], parts[4]

    # q4_lite's numbers; the row shapes below are asserted against them
    N, CONV, VALUE, HC_LR, HC_N, NV = 2048, 8192, 4096, 256, 4, 32
    new_rows = []
    for line in rows:
        f = line.split(" ")
        name = f[0]
        ne0, ne1 = int(f[7]), int(f[8])
        plan = None
        if name.endswith(".hc_attn_down_inject.weight") or name.endswith(".hc_ffn_down_inject.weight"):
            assert (ne0, ne1) == (HC_N * N, HC_LR + HC_N), (name, ne0, ne1)
            plan = [(name.replace("_down_inject", "_down"), HC_LR),
                    (name.replace("_down_inject", "_inject"), HC_N)]
        elif name.endswith(".attn_qkv_gate.weight"):
            assert (ne0, ne1) == (N, CONV + VALUE), (name, ne0, ne1)
            plan = [(name.replace("_qkv_gate", "_qkv"), CONV),
                    (name.replace("_qkv_gate", "_gate"), VALUE)]
        elif name.endswith(".ssm_beta_alpha.weight"):
            assert (ne0, ne1) == (N, 2 * NV), (name, ne0, ne1)
            plan = [(name.replace("_beta_alpha", "_beta"), NV),
                    (name.replace("_beta_alpha", "_alpha"), NV)]
        if plan is None:
            new_rows.append(line)
            continue
        for new_name, rows_n in plan:
            g = list(f)
            g[0] = new_name
            g[8] = str(rows_n)
            new_rows.append(" ".join(g))

    head_out = [f"# strata pack index v3 -- split of {pack.name} (qwen4_split_dense.py)",
                f"# align {align} pool {pool} tensors {len(new_rows)}"]
    (out / "index.txt").write_text("\n".join(head_out + new_rows) + "\n", encoding="utf-8")
    print(f"pack: {len(rows)} rows -> {len(new_rows)} rows; wrote {out}")


def q8_0_rows_to_bf16(raw, ne0):
    """Q8_0 bytes -> little-endian BF16 bytes (round to nearest even)."""
    import numpy as np
    nb = len(raw) // 34
    blk = np.frombuffer(raw, dtype=np.uint8).reshape(nb, 34)
    d = blk[:, 0:2].copy().view(np.float16).astype(np.float32).reshape(nb)
    q = blk[:, 2:34].copy().view(np.int8).astype(np.float32)
    f = (q * d[:, None]).reshape(-1)
    u = f.view(np.uint32).astype(np.uint64)
    u = (u + 0x7FFF + ((u >> 16) & 1)) & 0xFFFFFFFF
    return (u >> 16).astype(np.uint16).tobytes()


def dense_mode(pack, shard1):
    """Append the split hc_* projections to dense.bin as BF16 (index kind 4) and rewrite their rows.

    The engine's hyper-connection path requires hc_{attn,ffn}_{down,up,inject} to be Bf16InF32
    weights in the pack - served-from-GGUF is only wired for the Q8 verifier.  The packer left
    this model's Q8_0 down/inject rows "served", so they are dequantized (Q8_0 -> f32 -> BF16,
    nearest-even) and stored like hc_*_up already is.  +341 MiB of dense.bin for all 40 layers.
    """
    import numpy as np
    pack = pathlib.Path(pack)
    version, n_kv, kv_bytes, meta, tensors, data_start, align, _kv_entries = read_header(shard1)
    n_embd = meta["qwen4exp.embedding_length"]
    hc_lr = meta["qwen4exp.hyper_connection.low_rank"]
    hc = meta["qwen4exp.hyper_connection.count"]

    merged = {}
    for t in tensors:
        if (t["name"].endswith(".hc_attn_down_inject.weight") or t["name"].endswith(".hc_ffn_down_inject.weight")
                or t["name"].endswith(".ssm_beta_alpha.weight")):
            merged[t["name"]] = t

    lines = (pack / "index.txt").read_text(encoding="utf-8").splitlines()
    header = [l for l in lines if l.startswith("#")]
    rows = [l for l in lines if l and not l.startswith("#")]
    out_align = 64
    for h in header:
        if h.startswith("# align"):
            out_align = int(h.split()[2])

    dense_path = pack / "dense.bin"
    # the split pack's files are hard links to the original pack: copy before appending
    if dense_path.stat().st_nlink > 1:
        tmp = dense_path.with_suffix(".bin.tmp")
        shutil.copy2(dense_path, tmp)
        os.replace(tmp, dense_path)
    new_files = {}
    with open(shard1, "rb") as src, open(dense_path, "ab") as dst:
        size = dense_path.stat().st_size
        at = (size + out_align - 1) // out_align * out_align
        dst.write(b"\0" * (at - size))
        done = 0
        for merged_name, t in sorted(merged.items()):
            layer = int(merged_name.split(".")[1])
            ne0, ne1 = t["dims"][0], t["dims"][1]
            if merged_name.endswith(".ssm_beta_alpha.weight"):
                dt_rank = meta["qwen4exp.ssm.time_step_rank"]
                assert (ne0, ne1) == (n_embd, 2 * dt_rank), (merged_name, t["dims"])
                parts = (("_beta", 0, dt_rank), ("_alpha", dt_rank, 2 * dt_rank))
            else:
                if layer >= 40:
                    continue   # the MTP block: its hc rows are left out (no --mtp support here)
                assert (ne0, ne1) == (hc * n_embd, hc_lr + hc), (merged_name, t["dims"])
                parts = (("_down", 0, hc_lr), ("_inject", hc_lr, hc_lr + hc))
            assert t["type"] == 8, (merged_name, t["type"])
            rb = ne0 // 32 * 34
            src.seek(data_start + t["off"])
            raw = src.read(rb * ne1)
            if len(raw) != rb * ne1:
                raise EOFError(f"{merged_name}: short read")
            bf = np.frombuffer(q8_0_rows_to_bf16(raw, ne0), dtype=np.uint16)
            del raw
            for suffix, lo, hi in parts:
                name = (merged_name.replace("_down_inject", suffix) if "_down_inject" in merged_name
                        else merged_name.replace("_beta_alpha", suffix))
                part = bf[lo * ne0: hi * ne0].tobytes()
                at = (at + out_align - 1) // out_align * out_align
                pad = at - dst.tell()
                if pad > 0:
                    dst.write(b"\0" * pad)
                dst.write(part)
                new_files[name] = (at, len(part), ne0, hi - lo)
                at += len(part)
                done += len(part)
        dense_end = dst.tell()

    new_rows, kept = [], 0
    for line in rows:
        f = line.split(" ")
        name = f[0]
        if (name.endswith(".hc_attn_down_inject.weight") or name.endswith(".hc_ffn_down_inject.weight")
                or name.endswith(".ssm_beta_alpha.weight")):
            continue
        if ".nextn." in name:
            continue      # the MTP block's own tensors: not used without --mtp
        if name in new_files:
            off, nbytes, ne0, ne1 = new_files[name]
            new_rows.append(" ".join([name, "0", "4", str(off), str(nbytes), str(off), str(nbytes),
                                      str(ne0), str(ne1), "0", "0", "1", "0", "0", "0", "0", "0", "0", "0"]))
            kept += 1
            continue
        if (name.endswith(".hc_attn_down.weight") or name.endswith(".hc_attn_inject.weight") or
                name.endswith(".hc_ffn_down.weight") or name.endswith(".hc_ffn_inject.weight")):
            if int(name.split(".")[1]) >= 40:
                continue      # layer 40's split rows go with its merged row
        new_rows.append(line)

    total = sum((int(r.split(" ")[6]) + out_align - 1) // out_align * out_align for r in new_rows)
    head_out = [f"# strata pack index v3 -- split of {pack.name} (qwen4_split_dense.py)",
                f"# align {out_align} pool {total} tensors {len(new_rows)}"]
    (pack / "index.txt").write_text("\n".join(head_out + new_rows) + "\n", encoding="utf-8")
    print(f"dense.bin: {dense_end / 2**30:.2f} GiB (+{done / 2**20:.0f} MiB); hc tensors stored: {kept}; "
          f"index rows {len(new_rows)}, pool {total}")
    print("NOTE: layer 40 (MTP) hc rows are omitted; --mtp is not supported by this pack")


def main():
    ap = argparse.ArgumentParser()
    sub = ap.add_subparsers(dest="cmd", required=True)
    g = sub.add_parser("gguf")
    g.add_argument("--shard1", required=True)
    g.add_argument("--out", required=True)
    p = sub.add_parser("pack")
    p.add_argument("--pack", required=True)
    p.add_argument("--out", required=True)
    d = sub.add_parser("dense")
    d.add_argument("--pack", required=True)
    d.add_argument("--shard1", required=True)
    a = ap.parse_args()
    if a.cmd == "gguf":
        write_sidecar(a.shard1, a.out)
    elif a.cmd == "dense":
        dense_mode(a.pack, a.shard1)
    else:
        patch_pack(a.pack, a.out)


if __name__ == "__main__":
    main()
