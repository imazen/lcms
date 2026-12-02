#!/usr/bin/env python3
"""Measure how closely `lcms::lcms2` matches the public API of the `lcms2` crate.

Two compile probes, each built once against the real crate (to discard probes
that don't compile even there) and once against the shim:

  names  every public item of `lcms2` plus the `lcms2-sys` items behind the
         types `lcms2` re-exports (`PixelFormat` constants, enum variants,
         struct fields). An item is missing when its path fails to resolve.
  types  every non-generic function, coerced to the fn-pointer type of its
         upstream signature. Reports same / different / missing.

Also checks that every `lcms2-sys` `PixelFormat` constant has the same value
in the shim, and (with --tests) extracts the `#[test]` functions of `lcms2`
into the compat suite.

Needs: cargo-read (crate sources), nightly cargo-public-api, a C compiler
(lcms2-sys builds the C library). Usage: see `just lcms2-api-probe`.
"""

import argparse
import json
import os
import re
import shutil
import subprocess
import sys
from collections import Counter, defaultdict

HERE = os.path.dirname(os.path.abspath(__file__))
LCMS_CRATE = os.path.normpath(os.path.join(HERE, "..", "..", "crates", "lcms"))


def run(cmd, cwd=None, out=None, env=None):
    e = dict(os.environ, **(env or {}))
    with open(out, "w") if out else open(os.devnull, "w") as f:
        r = subprocess.run(cmd, cwd=cwd, stdout=f if out else subprocess.PIPE,
                           stderr=subprocess.PIPE, text=True, env=e)
    return r


def crate_src(spec, work):
    r = subprocess.run(["cargo", "read", spec, "--path-only"], capture_output=True, text=True, check=True)
    src = r.stdout.strip().splitlines()[-1]
    dst = os.path.join(work, os.path.basename(src))
    if not os.path.isdir(dst):
        shutil.copytree(src, dst)
        # standalone, even when the work dir sits inside a workspace
        with open(os.path.join(dst, "Cargo.toml"), "a") as f:
            f.write("\n[workspace]\n")
    return dst


def public_api(crate_dir, out):
    r = run(["cargo", "+nightly", "public-api", "-sss"], cwd=crate_dir, out=out)
    if r.returncode != 0:
        sys.exit(f"cargo public-api failed in {crate_dir}:\n{r.stderr[-2000:]}")


REEXPORTED = ["CIELab", "CIEXYZ", "CIExyY", "CIExyYTRIPLE", "ColorSpaceSignature", "InfoType",
              "Intent", "PixelFormat", "ProfileClassSignature", "TagSignature", "VideoSignalType",
              "ViewingConditions"]


def sys_items_as_lcms2(sys_api):
    out = set()
    for line in open(sys_api):
        for n in REEXPORTED:
            m = re.match(rf"^pub (?:(fn|const) )?lcms2_sys::(?:ffi::)?{n}::(\w+)(.*)$", line.strip())
            if m:
                kind, item, rest = m.groups()
                out.add(f"pub {kind + ' ' if kind else ''}lcms2::{n}::{item}{rest}")
    return sorted(out)


# ---- name probe ----------------------------------------------------------------

STD_TRAIT_METHODS = {"fmt", "drop", "clone", "deref", "deref_mut", "borrow", "borrow_mut", "as_ref",
                     "as_mut", "default", "from", "next", "eq", "partial_cmp", "cmp", "hash",
                     "into_iter", "try_from", "index"}
FFI_NAMES = {"as_ptr", "from_ptr", "from_ptr_mut", "CType", "Ref", "Target", "Owned", "into_ptr"}
GENERICS = re.compile(r"<[^<>]*(?:<[^<>]*(?:<[^<>]*>[^<>]*)*>[^<>]*)*>")


def name_items(lines):
    items, seen = [], set()
    for raw in lines:
        line = raw.strip()
        if not line.startswith("pub "):
            continue
        body = re.sub(r"^unsafe ", "", line[4:])
        kind = body.split(" ", 1)[0]
        if kind == "mod":
            continue
        if kind in ("fn", "const", "struct", "enum", "trait", "type", "use", "static"):
            rest = body[len(kind) + 1:]
        else:
            kind, rest = "member", body
        path = GENERICS.sub("", rest)
        path = re.split(r"[ (:]|\[", path.replace("::", "\x00"), maxsplit=1)[0].replace("\x00", "::")
        if kind == "member":
            kind = "field" if re.match(r"^[^ (]+: ", rest) else "variant"
        if not path.startswith("lcms2::"):
            continue
        tail = path[len("lcms2::"):]
        name = tail.split("::")[-1]
        if name in FFI_NAMES:
            cat = "ffi"
        elif kind == "fn" and "::" in tail and name in STD_TRAIT_METHODS:
            cat = "std-trait"
        elif kind == "type" and "::" in tail:
            cat = "assoc-type"
        else:
            cat = "api"
        if (kind, tail) not in seen:
            seen.add((kind, tail))
            items.append({"kind": kind, "path": tail, "cat": cat})
    return items


PRELUDE = """#![allow(unused, deprecated, non_snake_case, clippy::all)]
use std::fmt::{Debug, Display};
use std::ops::{Deref, DerefMut};
use std::borrow::{Borrow, BorrowMut};
use std::convert::{AsMut, AsRef};
use std::iter::Iterator;
"""


def name_probe(it, p):
    path = f"{p}::{it['path']}"
    k = it["kind"]
    if k in ("struct", "enum", "trait", "use", "variant") or (k == "type" and "::" not in it["path"]):
        return f"use {path} as _;"
    if k == "field":
        ty, field = path.rsplit("::", 1)
        return f"fn f(x: &{ty}) {{ let _ = &x.{field}; }}"
    if k == "type":
        return ""
    return f"fn f() {{ let _ = {path}; }}"


# ---- typed probe ---------------------------------------------------------------

TYPE_ARGS = {"Profile": "<GlobalContext>", "Transform": "<[u8; 3], [u8; 3], GlobalContext, AllowCache>",
             "Flags": "<AllowCache>", "Tag": "<'static>", "StagesIter": "<'static>"}
TRAIT_IMPL = {"CIELabExt": "CIELab", "CIEXYZExt": "CIEXYZ", "CIExzYExt": "CIExyY",
              "ColorSpaceSignatureExt": "ColorSpaceSignature"}
STD_SKIP = STD_TRAIT_METHODS | {"try_from"}


def map_types(s, p, sysp):
    s = s.replace("lcms2_sys::ffi::maybe_enum::", "@SYS@").replace("lcms2_sys::ffi::", "@SYS@")
    s = re.sub(r"(?<![:\w])lcms2::eval::", "@P@", s)
    s = re.sub(r"(?<![:\w])lcms2::", "@P@", s)
    s = s.replace("@SYS@", sysp).replace("@P@", f"{p}::")
    for a, b in (("alloc::vec::Vec", "Vec"), ("alloc::string::String", "String"),
                 ("core::option::Option", "Option"), ("core::result::Result", "Result"),
                 ("std::io::error::Result", "std::io::Result"),
                 ("core::mem::maybe_uninit::MaybeUninit", "std::mem::MaybeUninit")):
        s = s.replace(a, b)
    return s


def typed_items(lines):
    items = []
    for raw in lines:
        m = re.match(r"pub (unsafe )?fn lcms2::(.+)$", raw.strip())
        if not m:
            continue
        unsafe, rest = m.groups()
        head, paren, tail = rest.partition("(")
        head_ng = GENERICS.sub("", head)
        name = head_ng.split("::")[-1]
        generic = re.search(rf"::{name}<", head) is not None or (head_ng == name and "<" in head)
        params = paren + tail
        if generic or "impl " in params or name in STD_SKIP:
            items.append({"path": head_ng, "status": "skip"})
            continue
        depth = 0
        for i, ch in enumerate(params):
            depth += ch == "("
            depth -= ch == ")"
            if depth == 0:
                break
        owner = head.rsplit("::", 1)[0] if "::" in head else None
        items.append({"path": head_ng, "owner": owner, "name": name, "args": params[1:i],
                      "ret": params[i + 1:].strip(), "unsafe": bool(unsafe), "status": "probe"})
    return items


def typed_probe(it, p, sysp):
    args, ret = it["args"], it["ret"]
    owner = it["owner"]
    pre = f"{'unsafe ' if it['unsafe'] else ''}fn"
    if owner:
        on = re.sub(r"<.*", "", owner)
        if on in TRAIT_IMPL:
            impl = f"lcms2_sys::ffi::{TRAIT_IMPL[on]}" if p == "lcms2" else f"{p}::{TRAIT_IMPL[on]}"
            a = args.replace("&mut self", f"&mut {impl}").replace("&self", f"&{impl}")
            a = re.sub(r"\bSelf\b", impl, re.sub(r"^self\b", impl, a))
            r = re.sub(r"\bSelf\b", impl, ret)
            return (f"use {p}::{on}; let _: {pre}({map_types(a, p, sysp)}) {map_types(r, p, sysp)}"
                    f" = <{impl} as {on}>::{it['name']};")
        conc = on + TYPE_ARGS.get(on, "")
        self_ty = f"{p}::{conc}"
        args = re.sub(r"&'?\w* ?mut self", "@MSELF@", args)
        args = args.replace("&self", "@RSELF@")
        args = re.sub(r"^self\b", "@SELF@", args)
        args = map_types(args, p, sysp)
        args = args.replace("@MSELF@", f"&mut {self_ty}").replace("@RSELF@", f"&{self_ty}").replace("@SELF@", self_ty)
        args = re.sub(r"\bSelf\b", self_ty, args)
        ret = re.sub(r"\bSelf\b", self_ty, map_types(ret, p, sysp))
        path = f"{p}::{conc.replace('<', '::<', 1) if '<' in conc else on}::{it['name']}"
    else:
        args, ret = map_types(args, p, sysp), map_types(ret, p, sysp)
        path = f"{p}::{it['name']}"
    sig = re.sub(r"\b(Ctx|C)\b", "GlobalContext", f"{pre}({args}) {ret}")
    sig = sig.replace(f"{p}::GlobalContext", "GlobalContext")
    return f"let _: {sig} = {path};"


# ---- driver --------------------------------------------------------------------

MISSING = {"E0599", "E0425", "E0432", "E0433", "E0412", "E0405", "E0603", "E0624", "E0616", "E0609",
           "E0574", "E0531", "E0423"}


def write_bin(path, header, probes):
    lines = [header]
    for i, body in enumerate(probes):
        lines.append(f"mod t{i} {{ use super::*; {body} }}")
    lines.append("fn main() {}")
    open(path, "w").write("\n".join(lines) + "\n")
    return len(header.split("\n"))  # line number of probe 0 is this + 1


def check(probe_dir, target, binname):
    r = run(["cargo", "check", "--bin", binname, "--message-format", "short"], cwd=probe_dir,
            env={"CARGO_TARGET_DIR": target})
    per = defaultdict(set)
    for line in r.stderr.splitlines():
        m = re.match(rf"src/bin/{binname}\.rs:(\d+):\d+: error(?:\[(E\d+)\])?: (.*)", line)
        if m:
            per[int(m.group(1))].add(m.group(2) or "other")
    if r.returncode != 0 and not per:
        sys.exit(f"{binname} failed outside the probes:\n{r.stderr[-3000:]}")
    if any("expected item" in l or "unclosed delimiter" in l for l in r.stderr.splitlines()):
        sys.exit(f"{binname}: probe file does not parse:\n{r.stderr[-3000:]}")
    return per


def main():
    ap = argparse.ArgumentParser()
    ap.add_argument("--lcms2", default="6.3.0")
    ap.add_argument("--sys", default="4.2.0")
    ap.add_argument("--work", required=True)
    ap.add_argument("--tests", help="write the extracted lcms2 #[test] fns to this file")
    a = ap.parse_args()
    work = os.path.abspath(a.work)
    os.makedirs(work, exist_ok=True)
    up_src = crate_src(f"lcms2=={a.lcms2}", work)
    sys_src = crate_src(f"lcms2-sys=={a.sys}", work)
    public_api(up_src, f"{work}/lcms2.txt")
    public_api(sys_src, f"{work}/lcms2-sys.txt")
    up_lines = open(f"{work}/lcms2.txt").read().splitlines()
    combined = up_lines + sys_items_as_lcms2(f"{work}/lcms2-sys.txt")

    probe = f"{work}/probe"
    os.makedirs(f"{probe}/src/bin", exist_ok=True)
    open(f"{probe}/Cargo.toml", "w").write(f"""[package]
name = "lcms2-api-probe"
version = "0.0.0"
edition = "2024"
publish = false

[dependencies]
lcms2 = "={a.lcms2}"
lcms2-sys = "={a.sys}"
lcms = {{ path = "{LCMS_CRATE}", features = ["lcms2-api"] }}

[workspace]
""")
    target = f"{work}/target"

    names = name_items(combined)
    typed = typed_items(up_lines)
    results = {}
    for tag, p, sysp in (("up", "lcms2", "lcms2_sys::ffi::"), ("ours", "lcms::lcms2", "lcms::lcms2::")):
        off = write_bin(f"{probe}/src/bin/names_{tag}.rs", PRELUDE, [name_probe(it, p) for it in names])
        hdr = PRELUDE + f"use {p}::{{GlobalContext, AllowCache}};"
        offt = write_bin(f"{probe}/src/bin/types_{tag}.rs", hdr,
                         [f"fn f() {{ {typed_probe(it, p, sysp)} }}" if it["status"] == "probe" else ""
                          for it in typed])
        results[tag] = ({ln - off - 1: c for ln, c in check(probe, target, f"names_{tag}").items()},
                        {ln - offt - 1: c for ln, c in check(probe, target, f"types_{tag}").items()})
    # The upstream build validates the generator: most probes must compile there.
    unresolved = {i: c for i, c in results["up"][0].items() if c & MISSING}
    for what, n, errs in (("names", len(names), unresolved), ("types", len(typed), results["up"][1])):
        if len(errs) > n // 10:
            sys.exit(f"{len(errs)} of {n} {what} probes fail against lcms2 itself: generator bug")

    S = open(f"{sys_src}/src/ffi.rs").read()
    blk = S[S.index("impl PixelFormat {"):]
    blk = blk[:blk.index("\n}")]
    consts = re.findall(r"pub const (\w+): PixelFormat", blk)
    open(f"{probe}/src/bin/pixfmt.rs", "w").write(
        "fn main() {\n" + "\n".join(
            f'    assert_eq!(lcms::lcms2::PixelFormat::{n}.0, lcms2::PixelFormat::{n}.0, "{n}");' for n in consts)
        + f'\n    println!("{len(consts)} of {len(consts)} PixelFormat values equal");\n}}\n')
    r = run(["cargo", "run", "-q", "--bin", "pixfmt"], cwd=probe, env={"CARGO_TARGET_DIR": target})

    # ---- report
    print(f"lcms2 {a.lcms2} + lcms2-sys {a.sys} re-exported items vs lcms::lcms2\n")
    upn, ourn = results["up"][0], results["ours"][0]
    counts, lists = defaultdict(Counter), defaultdict(list)
    for i, it in enumerate(names):
        if it["kind"] == "type" and "::" in it["path"]:
            st = "not probed"
        elif upn.get(i, set()) & MISSING:
            st = "probe artifact"
        elif ourn.get(i, set()) & MISSING:
            st = "missing"
        else:
            st = "present"
        counts[it["cat"]][st] += 1
        if st == "missing":
            lists[it["cat"]].append(it["path"])
    print("names:")
    for cat in ("api", "std-trait", "ffi", "assoc-type"):
        print(f"  {cat:10} " + ", ".join(f"{k} {v}" for k, v in sorted(counts[cat].items())))
    for cat in ("api", "std-trait"):
        for p_ in lists[cat]:
            print(f"    missing {cat}: {p_}")
    upt, ourt = results["up"][1], results["ours"][1]
    tc, tl = Counter(), defaultdict(list)
    for i, it in enumerate(typed):
        if it["status"] != "probe":
            tc["skipped (generic / impl-trait / std trait)"] += 1
        elif i in upt:
            tc["probe artifact"] += 1
        elif not ourt.get(i):
            tc["same signature"] += 1
        elif ourt[i] <= MISSING:
            tc["missing"] += 1
            tl["missing"].append(it["path"])
        else:
            tc["different signature"] += 1
            tl["different signature"].append(it["path"])
    print("\nsignatures:")
    for k, v in tc.items():
        print(f"  {k}: {v}")
    for k in ("different signature", "missing"):
        for p_ in tl[k]:
            print(f"    {k}: {p_}")
    print("\n" + (r.stdout.strip() or r.stderr.strip()[-500:]))

    if a.tests:
        extract_tests(f"{up_src}/src", a.tests, a.lcms2)


def extract_tests(src, out_path, version):
    order = ["profile.rs", "mlu.rs", "namedcolorlist.rs", "pipeline.rs", "tonecurve.rs", "context.rs",
             "ext.rs", "flags.rs", "locale.rs", "tag.rs"]
    files = order + sorted(f for f in os.listdir(src) if f.endswith(".rs") and f not in order)
    out = []
    for f in files:
        text = open(os.path.join(src, f)).read()
        for m in re.finditer(r"#\[test\]\s*\n", text):
            i = text.index("{", m.end())
            depth, j = 0, i
            while True:
                depth += text[j] == "{"
                depth -= text[j] == "}"
                if depth == 0:
                    break
                j += 1
            block = text[m.start():j + 1]
            name = re.search(r"fn (\w+)", block).group(1)
            lines = block.split("\n")
            indent = min((len(x) - len(x.lstrip()) for x in lines[1:] if x.strip()), default=0)
            first = len(text[text.rfind("\n", 0, m.start()) + 1:m.start()])
            indent = min(indent, first) if first else indent
            lines = [lines[0]] + [x[indent:] if x.startswith(" " * indent) else x for x in lines[1:]]
            out.append(f"// -- {f}::{name}\n" + "\n".join(lines) + "\n")
    header = f"""//! The `lcms2` crate's own test suite, extracted from `lcms2` {version}
//! (github.com/kornelski/rust-lcms2), MIT license. Copyright (c) the
//! lcms2-rs contributors. Used per MIT terms as a compat gate: every test
//! must pass against `lcms::lcms2`. Only the import (`lcms2::` →
//! `lcms::lcms2::`) and rustfmt layout differ from upstream. Regenerate
//! with `just lcms2-api-tests`.
#![allow(unused, clippy::default_constructed_unit_structs)]
use lcms::lcms2::*;

"""
    open(out_path, "w").write(header + "\n".join(out))
    print(f"wrote {len(out)} tests to {out_path}")


if __name__ == "__main__":
    main()
