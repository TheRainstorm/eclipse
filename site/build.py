#!/usr/bin/env python3
"""Build the GitHub Pages artifact exclusively from the public documentation."""
import argparse
import base64
import hashlib
import json
import posixpath
import re
import shutil
import subprocess
import tarfile
import tempfile
import tomllib
import unicodedata
import urllib.request
from collections import defaultdict
from functools import cache
from html import escape
from html.parser import HTMLParser
from pathlib import Path, PurePosixPath
from urllib.parse import quote, unquote, urlsplit, urlunsplit

from jinja2 import Environment, FileSystemLoader, select_autoescape
from markdown_it import MarkdownIt

SITE = Path(__file__).resolve().parent
ROOT = SITE.parent
REPO = "https://github.com/TheRainstorm/eclipse"
GROUPS = {
    "guides": ("使用指南", "连接、画质、多屏和主机共享"),
    "architecture": ("架构与实现", "原生协议、媒体管线与输入"),
    "development": ("构建与开发", "Windows、Linux 构建和工程验证"),
    "performance": ("性能与测量", "追踪帧、诊断延迟和比较采样"),
    "compatibility": ("兼容性研究", "UU 独立插件与协议研究"),
    "releases": ("版本记录", "按版本查阅改动与升级说明"),
    "legal": ("许可与依赖", "项目授权、第三方组件和分发条款"),
    "project": ("项目方向", "产品愿景、计划和完成标准"),
}
# Only these already-public figures are referenced by the documentation.
FIGURES = {"docs/assets/latency-profiling/final-results.svg", "docs/images/moonlight-latency-reference.png"}
MERMAID_VERSION = "12.4.0"
MERMAID_SHA512 = "j2gvsGUFeS/53WdYLl9H5G2YtMZX9G/PlCvV3E5Pf4j5XSnK19DwazU6wki7OTcKeYKed7+qujRDLhy8NV2zBg=="
TEMPLATES = Environment(loader=FileSystemLoader(SITE / "templates"), autoescape=select_autoescape(["html"]))
MARKDOWN = MarkdownIt("commonmark", {"html": False}).enable(["table", "strikethrough"])
TRACKED = set(subprocess.check_output(["git", "ls-files", "-z"], cwd=ROOT).decode().rstrip("\0").split("\0"))


def public_file(name):
    path = ROOT / name
    if name not in TRACKED or path.resolve() != path or not path.is_file():
        raise ValueError(f"Missing public source: {name}")
    return path


def page_path(name):
    p = PurePosixPath(name)
    return str(p.with_name("index.html") if p.name == "README.md" else p.with_suffix(".html"))


def relative(current, dest):
    return quote(posixpath.relpath(dest, posixpath.dirname(current) or "."), safe="/._-")


def slug(title):
    return re.sub(r"\s+", "-", "".join(c for c in title.lower() if c in "-_" or c.isspace()
                                      or unicodedata.category(c)[0] in "LN"))


def inspect(name):
    p = PurePosixPath(name)
    doc = {"source": name, "page": page_path(name), "title": p.stem, "sections": [],
           "category": p.parts[1] if len(p.parts) > 2 else "project", "diagram": False}
    used = set()
    has_title = False
    tokens = MARKDOWN.parse(public_file(name).read_text(encoding="utf-8"))
    for i, token in enumerate(tokens):
        if token.type == "heading_open":
            inline = tokens[i + 1]
            title = "".join(t.content for t in inline.children if t.type in {"text", "code_inline"})
            identifier = slug(title) or "section"
            original = identifier
            n = 0
            while identifier in used:
                n += 1
                identifier = f"{original}-{n}"
            used.add(identifier)
            token.attrSet("id", identifier)
            if token.tag == "h1" and not has_title:
                doc["title"] = title
                has_title = True
            elif token.tag in {"h1", "h2", "h3"}:
                doc["sections"].append(("h3" if token.tag == "h3" else "h2", identifier, title))
        elif token.type == "fence" and token.info.strip() == "mermaid":
            doc["diagram"] = True
    doc["tokens"] = tokens
    return doc


def rewrite(url, doc, docs, is_image=False):
    parts = urlsplit(url)
    if parts.scheme in {"https", "http", "mailto"}:
        return url
    if parts.scheme or parts.netloc or parts.path.startswith("/"):
        raise ValueError(f"{doc['source']}: unsupported URL {url!r}")
    if not parts.path:
        return url
    dest = posixpath.normpath(posixpath.join(posixpath.dirname(doc["source"]), unquote(parts.path)))
    if dest in docs:
        path = relative(doc["page"], docs[dest]["page"])
    elif dest in FIGURES:
        public_file(dest)
        path = relative(doc["page"], dest)
    elif is_image:
        raise ValueError(f"Review new public figure before adding it: {dest}")
    elif dest.startswith("plugins/"):
        pin = plugin_revision()
        path = f"https://github.com/TheRainstorm/uu-client-plugins/blob/{pin}/" + quote(dest.removeprefix("plugins/"))
    elif dest in TRACKED:
        path = f"{REPO}/blob/master/" + quote(dest)
    elif any(p.startswith(dest + "/") for p in TRACKED):
        path = f"{REPO}/tree/master/" + quote(dest)
    else:
        raise ValueError(f"{doc['source']}: unresolved relative link {url!r}")
    if path.startswith("https://"):
        return path + (("?" + parts.query) if parts.query else "") + (("#" + parts.fragment) if parts.fragment else "")
    return urlunsplit(("", "", path, parts.query, parts.fragment))


@cache
def plugin_revision():
    return json.loads(public_file("tools/release/uu-plugin.json").read_text())["revision"]


def diagram(tokens, idx, options, env):
    token = tokens[idx]
    if token.info.strip() == "mermaid":
        return f'<pre class="mermaid">{escape(token.content)}</pre>\n'
    return MARKDOWN.renderer.rules["fence_original"](tokens, idx, options, env)


MARKDOWN.renderer.rules["fence_original"] = MARKDOWN.renderer.rules["fence"]
MARKDOWN.renderer.rules["fence"] = diagram


def render_doc(doc, docs):
    for token in doc["tokens"]:
        for node in token.children or ():
            if node.type in {"image", "link_open"}:
                key = "src" if node.type == "image" else "href"
                node.attrSet(key, rewrite(node.attrGet(key), doc, docs, node.type == "image"))
    return MARKDOWN.renderer.render(doc["tokens"], MARKDOWN.options, {})


def mermaid(dest, cached):
    with tempfile.TemporaryDirectory() as temp:
        path = cached or Path(temp) / "mermaid.tgz"
        if cached is None:
            url = f"https://registry.npmjs.org/mermaid/-/mermaid-{MERMAID_VERSION}.tgz"
            with urllib.request.urlopen(url, timeout=60) as src, path.open("wb") as out:
                shutil.copyfileobj(src, out)
        with path.open("rb") as src:
            if base64.b64encode(hashlib.file_digest(src, "sha512").digest()).decode() != MERMAID_SHA512:
                raise ValueError("Mermaid package integrity check failed")
        with tarfile.open(path) as archive:
            for member, name in [("dist/mermaid.min.js", "mermaid.js"), ("LICENSE", "mermaid-license.txt"),
                                 ("THIRD_PARTY_NOTICES", "mermaid-notices.txt")]:
                (dest / name).write_bytes(archive.extractfile("package/" + member).read())


class Links(HTMLParser):
    def __init__(self):
        super().__init__()
        self.ids = set()
        self.links = []

    def handle_starttag(self, tag, attrs):
        for key, value in attrs:
            if key == "id":
                if value in self.ids:
                    raise ValueError(f"Duplicate anchor {value}")
                self.ids.add(value)
            if key in {"src", "href"} and value:
                self.links.append(value)


def verify(out):
    pages = {}
    for path in out.rglob("*.html"):
        parser = Links()
        parser.feed(path.read_text())
        pages[path] = parser
    for path, page in pages.items():
        for link in page.links:
            url = urlsplit(link)
            if url.scheme in {"https", "http", "mailto"}:
                continue
            if url.netloc or url.scheme or url.path.startswith("/"):
                raise ValueError(f"Non-portable URL in {path}: {link}")
            target = (path.parent / unquote(url.path)).resolve() if url.path else path
            if target.is_dir():
                target /= "index.html"
            if not target.is_relative_to(out) or not target.is_file():
                raise ValueError(f"Missing destination in {path.name}: {link}")
            if url.fragment and target in pages and unquote(url.fragment) not in pages[target].ids:
                raise ValueError(f"Missing anchor in {path.name}: {link}")
    return len(pages)


def build(out, archive):
    docs = {p: inspect(p) for p in sorted(TRACKED) if p.startswith("docs/") and p.endswith(".md")}
    groups = defaultdict(list)
    for doc in docs.values():
        if doc["source"] != "docs/README.md":
            if doc["category"] not in GROUPS:
                raise ValueError(f"Assign a category for {doc['source']}")
            groups[doc["category"]].append(doc)
    for key, entries in groups.items():
        entries.sort(key=lambda d: (not d["source"].endswith("/README.md"), d["title"].lower()))
        if key == "releases":
            entries.sort(key=lambda d: tuple(int(x) for x in re.match(r"v(\d+)\.(\d+)\.(\d+)", PurePosixPath(d["source"]).stem).groups())
                         if re.match(r"v\d+\.\d+\.\d+", PurePosixPath(d["source"]).stem) else (999,), reverse=True)
    version = tomllib.loads(public_file("Cargo.toml").read_text())["workspace"]["package"]["version"]
    assets = out / "assets"
    assets.mkdir(parents=True)
    for name in ("theme.css", "site.js"):
        shutil.copy2(SITE / "static" / name, assets / name)
    shutil.copy2(public_file("assets/branding/eclipse-256.png"), assets / "eclipse.png")
    shutil.copy2(public_file("tools/internet/server.example.yaml"), assets / "server.example.yaml")
    mermaid(assets, archive)
    for name in FIGURES:
        target = out / name
        target.parent.mkdir(parents=True, exist_ok=True)
        shutil.copy2(public_file(name), target)
    base = dict(groups=groups, categories=GROUPS, repo=REPO, version=version)
    def write(name, template, **values):
        target = out / name
        target.parent.mkdir(parents=True, exist_ok=True)
        html = TEMPLATES.get_template(template).render(**base, **values, href=lambda dest: relative(name, dest), current=name)
        target.write_text(html, encoding="utf-8")
    write("index.html", "home.html", title="Eclipse 日蚀 · 开源远程桌面", release=f"docs/releases/v{version}.html" if f"docs/releases/v{version}.md" in docs else "docs/releases/index.html")
    for doc in docs.values():
        write(doc["page"], "library.html" if doc["source"] == "docs/README.md" else "article.html",
              title=doc["title"] + " · Eclipse 文档", doc=doc, body=render_doc(doc, docs))
    (out / ".nojekyll").touch()
    count = verify(out)
    print(f"Verified {count} HTML pages from {len(docs)} public Markdown files, {sum(d['diagram'] for d in docs.values())} pages with diagrams.")


if __name__ == "__main__":
    parser = argparse.ArgumentParser()
    parser.add_argument("--mermaid-archive", type=Path, help="Verified offline copy of the pinned npm tarball")
    args = parser.parse_args()
    # The output location is fixed so a typo cannot replace source or user files.
    dist = ROOT / "dist"
    dist.mkdir(exist_ok=True)
    with tempfile.TemporaryDirectory(dir=dist) as tmp:
        staged = Path(tmp) / "pages"
        build(staged, args.mermaid_archive)
        dest = dist / "pages"
        if dest.exists():
            shutil.rmtree(dest)
        staged.rename(dest)
