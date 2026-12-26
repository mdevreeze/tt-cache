"""<include file="..." path="..."/> in documentation comments: the compiler copies XML from a file that is no MSBuild item.  Shared by
gen.py (`tt-cache run` puts the files it finds into the key, or runs the task uncached) and crates/tt-cache-stage/src/docs/include.rs (generated sources, after the build).

What the compiler does (checked on SDK 9): the file name is literal (no properties, no wildcards, case-sensitive, a backslash is no
separator), looked up next to the source - its real path, not a #line one - and then in the project directory.  An included file is
expanded the same way.  Only text is looked at here, so a string or a comment can count too: that only costs hits."""
import codecs
import html
import re
import struct
import zlib

SUFFIXES = (".cs", ".vb", ".fs", ".fsi", ".razor", ".cshtml", ".tt")
GENERATED = (".razor", ".cshtml", ".tt")            # the compiler sees C# generated from these, at a path only the generator knows
_TAG = re.compile(r"<include(?![\w.:-])((?:[^\"'>]|\"[^\"]*\"|'[^']*')*)", re.I)
_FILE = re.compile(r"\bfile\s*=\s*(?:\"([^\"]*)\"|'([^']*)')?", re.I)
_CONTROL = bytes([*range(9), *range(14, 32)])
_BASE64 = "ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/"
_BOMS = ((codecs.BOM_UTF8, "utf-8"), (codecs.BOM_UTF32_LE, "utf-32-le"), (codecs.BOM_UTF32_BE, "utf-32-be"),
         (codecs.BOM_UTF16_LE, "utf-16-le"), (codecs.BOM_UTF16_BE, "utf-16-be"))


_XML_ENC = re.compile(rb"\s*<\?xml[^>]*?\sencoding\s*=\s*[\"']([^\"']*)", re.I)
# what a name must not have when the encoding of the text is a guess: each code page has its own characters beyond ASCII, and some
# (UTF-7, HZ, ISO-2022) write theirs in ASCII after an escape.  A wrongly read name can be the name of another file
_WIDE, _ESCAPES, _ANY = re.compile(r"[^\x00-\x7f]"), re.compile(r"[^\x00-\x7f]|[+~\x1b\x0e\x0f]"), re.compile("")


def _text(data: bytes, page: bool) -> tuple[str, re.Pattern | None]:
    """(the text, what makes a name in it uncertain).  page: the project or the XML declaration names another encoding than UTF-8"""
    for bom, enc in _BOMS:                              # a byte order mark comes before everything else
        if data.startswith(bom):
            try:
                return data[len(bom):].decode(enc), None
            except UnicodeDecodeError:
                return data[len(bom):].decode(enc, "replace"), _WIDE
    if b"\0" in data:                                   # UTF-16/32 without a mark
        for enc in ("utf-32-le", "utf-32-be", "utf-16-le", "utf-16-be"):
            try:
                text = data.decode(enc)
            except UnicodeDecodeError:
                continue
            if "<include" in text.lower():
                return text, None
        return data.replace(b"\0", b"").decode("latin-1"), _ANY
    try:
        return data.decode("utf-8"), _ESCAPES if page else None
    except UnicodeDecodeError:
        return data.decode("latin-1"), _ESCAPES if page else _WIDE


def names(data: bytes, source: bool = True, page: bool = False) -> list[str | None]:
    """the file names of the includes in a source (after /// or ''' on the line, or /** anywhere before) or, source=False, in an XML
    file.  None = an include whose file name cannot be read from the text (code that puts a doc comment together, a character whose
    encoding is uncertain).  page: the source can be compiled with a CodePage that is not UTF-8 (gen.py assumes so for every source:
    a target can set one during the build)"""
    if b"\0" not in data and data and b"<" not in data and b" " not in data and not _utf8(data):
        return [None]                                  # no ASCII at all (an EBCDIC CodePage)
    if b"<include" not in (data if b"\0" not in data else data.replace(b"\0", b"")).lower():
        return []
    if not source and (m := _XML_ENC.match(data)):
        page = m.group(1).lower() not in (b"utf-8", b"utf8", b"us-ascii", b"ascii")
    (text, doubt), out = _text(data, page), []
    for m in _TAG.finditer(text):
        if source:
            line = text[max(text.rfind("\n", 0, m.start()), text.rfind("\r", 0, m.start())) + 1:m.start()]
            if "///" not in line and "'''" not in line and text.find("/**", 0, m.start()) < 0:
                continue
        for f in _FILE.finditer(m.group(1)):           # no file attribute: the compiler reads nothing (CS1590)
            raw = f.group(1) or f.group(2) or ""
            v = html.unescape(raw)
            out.append(None if not v or doubt and doubt.search(raw) or "\0" in v or source and v.endswith("\\") else v)
    return list(dict.fromkeys(out))


def _utf8(data: bytes) -> bool:
    try:
        data.decode("utf-8")
        return True
    except UnicodeDecodeError:
        return False


def generated(data: bytes) -> str | None:
    """why a generated source counts as one with an include, else None.  Its generator picks the encoding and the pdb does not say which
    (the same rule as Readable in TtCompileCache.cs): a byte order mark, or strict UTF-8 without control characters that does not look
    like UTF-7, where the `<` before a name is `+ADw-`; anything else can hide one"""
    enc = next((e for bom, e in _BOMS if data.startswith(bom)), "utf-8")
    try:
        text = data.decode(enc)
    except UnicodeDecodeError:
        text = "\0"
    heads = (text[:m.start()] for m in re.finditer("-include", text, re.I)) if "-include" in text.lower() else ()
    raw = text.encode("utf-8", "replace")
    if len(raw.translate(None, _CONTROL)) != len(raw) or any("+" in h[len(h.rstrip(_BASE64)):-1] for h in heads):
        return "is in an encoding that tt-cache cannot establish: it can have an <include> documentation comment"
    return "has an <include> documentation comment" if names(data) else None


def assembly_of(head: bytes) -> str | None:
    """the assembly name in the first bytes of a documentation file the compiler wrote, else None"""
    m = re.search(rb"<doc>\s*<assembly>\s*<name>([^<]+)</name>", head)
    return html.unescape(m.group(1).decode("utf-8", "replace")).strip() if m else None      # VB puts it on a line of its own


def _inflate(b: bytes, size: int) -> bytes | None:
    try:
        out = zlib.decompressobj(-15).decompress(b, size + 1)
    except zlib.error:
        return None
    return out if len(out) == size else None


EMBEDDED = bytes.fromhex("1b578a0e26696e46b4ad8ab04611f5fe")     # 0E8A571B-6926-466E-B4AD-8AB04611F5FE


def portable_pdbs(data: bytes):
    """the portable pdb that a .pdb is, or that an assembly has inside (DebugType embedded)"""
    if data.startswith(b"BSJB"):
        yield data
    at = data.find(b"MPDB") if data.startswith(b"MZ") else -1
    while at >= 0:
        size = struct.unpack_from("<i", data, at + 4)[0] if at + 8 <= len(data) else 0
        pdb = _inflate(data[at + 8:], size) if 0 < size < 1 << 30 else None
        if pdb and pdb.startswith(b"BSJB"):
            yield pdb
        at = data.find(b"MPDB", at + 4)


def _blob(blob: bytes, o: int) -> bytes:
    """the blob at offset o of a #Blob heap: its compressed length, then the bytes"""
    n, o = _uint(blob, o)
    return blob[o:o + n]


def _uint(b: bytes, o: int) -> tuple[int, int]:
    """a compressed unsigned integer at o, and where the next one starts"""
    return ((b[o], o + 1) if b[o] < 0x80 else ((b[o] & 0x3F) << 8 | b[o + 1], o + 2) if b[o] < 0xC0
            else (int.from_bytes(b[o:o + 4], "big") & 0x1FFFFFFF, o + 4))


def embedded_sources(data: bytes):
    """(the path the compiler recorded for it, its bytes) of each source in a portable pdb (generated ones always are): the rows of its
    CustomDebugInformation table whose parent is a Document (ECMA-335 II.24 and the Portable PDB format).  The path is None when the
    parent is no Document.  Raises ValueError, struct.error or IndexError for a file that is none"""
    at = 16 + struct.unpack_from("<I", data, 12)[0]
    count, at, heaps = struct.unpack_from("<H", data, at + 2)[0], at + 4, {}
    for _ in range(count):
        off, size = struct.unpack_from("<II", data, at)
        end = data.index(b"\0", at + 8)
        heaps[data[at + 8:end]] = data[off:off + size]
        at += 8 + ((end - at - 8) // 4 + 1) * 4
    blob, guid, tables, info = heaps[b"#Blob"], heaps[b"#GUID"], heaps[b"#~"], heaps[b"#Pdb"]

    def counts(buf, mask, at):
        res = {}
        for i in range(64):
            if mask >> i & 1:
                res[i], at = struct.unpack_from("<I", buf, at)[0], at + 4
        return res, at
    rows, _ = counts(info, struct.unpack_from("<Q", info, 24)[0], 32)             # of the assembly's own tables
    sizes = tables[6]
    here, at = counts(tables, struct.unpack_from("<Q", tables, 8)[0], 24)
    rows.update(here)
    S, G, B = (4 if sizes & bit else 2 for bit in (1, 2, 4))

    def index(*ts, bits=0):
        return 4 if max(rows.get(t, 0) for t in ts) >= 1 << (16 - bits) else 2
    method, imports = index(0x06), index(0x35)
    parent = index(0x06, 0x04, 0x01, 0x02, 0x08, 0x09, 0x0A, 0x00, 0x0E, 0x17, 0x14, 0x11, 0x1A, 0x1B, 0x20, 0x23, 0x26, 0x27, 0x28, 0x2A, 0x2C,
                   0x2B, 0x30, 0x32, 0x33, 0x34, 0x35, bits=5)
    width = {0x30: 2 * B + 2 * G, 0x31: index(0x30) + B, 0x32: method + imports + index(0x33) + index(0x34) + 8, 0x33: 4 + S, 0x34: S + B,
             0x35: imports + B, 0x36: 2 * method, 0x37: parent + G + B}
    start = {}
    for t in sorted(here):
        start[t] = at
        at += here[t] * width[t]

    def document(row: int) -> str | None:
        """the name of Document row `row` (1-based): a separator, then the blobs of its parts"""
        if not 0 < row <= here.get(0x30, 0):
            return None
        o = start[0x30] + (row - 1) * width[0x30]
        name = _blob(blob, int.from_bytes(tables[o:o + B], "little"))
        sep, parts, i = name[:1].decode("latin-1"), [], 1
        while i < len(name):
            part, i = _uint(name, i)
            parts.append(_blob(blob, part).decode("utf-8", "replace") if part else "")
        return ("" if sep == "\0" else sep).join(parts)
    for i in range(here.get(0x37, 0)):
        row = start[0x37] + i * width[0x37]
        owner = int.from_bytes(tables[row:row + parent], "little")
        row += parent
        kind = int.from_bytes(tables[row:row + G], "little")
        if guid[16 * (kind - 1):16 * kind] != EMBEDDED:
            continue
        v = _blob(blob, int.from_bytes(tables[row + G:row + G + B], "little"))
        size = struct.unpack_from("<i", v, 0)[0] if len(v) >= 4 else 0
        text = _inflate(v[4:], size) if size > 0 else v[4:]
        if text is None:
            raise ValueError("a damaged embedded source")
        yield (document(owner >> 5) if owner & 0x1F == 22 else None), text
