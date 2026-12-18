"""Record and replay the model traffic of a run at the HTTP layer, so any implementation of `fastbrowse serve` can
be driven by the same model responses.

The agent is pointed at a local proxy through FASTBROWSE_DECISION_BASE_URL and FASTBROWSE_LLM_BASE_URL. Jev requests
arrive under `/jev` and LLM requests under `/llm`:

- `record` forwards each POST to OpenRouter with the real key, keeps the response and returns it.
- `replay` answers from what was kept, and answers a request it has never seen with HTTP 404.

A response is filed under the sha256 of the request path and the request body as canonical JSON (sorted keys,
values that vary between identical runs replaced by placeholders). Headers are never part of the key, so the
bearer token is not either. One key can hold more than one response: the agent races a slow call with an identical
twin, and retries a failed one with the same body. They are served in the order they were recorded, and the last
one again once they run out.

A miss is the signal that two runs asked different questions. Each is logged with its purpose and model and a
unified diff against the nearest body recorded on the same path.
"""

import base64
import contextlib
import difflib
import hashlib
import json
import math
import re
import sys
import threading
import time
from collections.abc import Callable, Iterable, Iterator
from dataclasses import dataclass, field
from enum import StrEnum
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
from pathlib import Path
from typing import Any, Self

import httpx

CASSETTE_VERSION = 2

JEV_MOUNT = "/jev"
LLM_MOUNT = "/llm"

UPSTREAMS = {JEV_MOUNT: "https://openrouter.ai/api", LLM_MOUNT: "https://openrouter.ai/api/v1"}
"""Where `record` sends each mount: the hosts a run with only OPENROUTER_API_KEY set would call."""

MISS_STATUS = 404
"""Not a status the clients retry, so a miss ends the call at once instead of costing a backoff."""


class Latency(StrEnum):
    ZERO = "zero"
    """Answer at once: what is left is the agent's own time."""
    RECORDED = "recorded"
    """Wait as long as the provider took when the response was recorded."""


_WEEKDAY = r"(?:Monday|Tuesday|Wednesday|Thursday|Friday|Saturday|Sunday)"

CANONICAL_RULES: tuple[tuple[re.Pattern[str], str], ...] = (
    # Fixture sites may use different loopback ports, but a port is never what tells two questions apart.
    (re.compile(r"(?<=//127\.0\.0\.1:)\d{1,5}|(?<=//localhost:)\d{1,5}|(?<=//\[::1\]:)\d{1,5}"), "<port>"),
    (re.compile(r"(?<=\b127\.0\.0\.1:)\d{1,5}|(?<=\blocalhost:)\d{1,5}"), "<port>"),
    # A date with its weekday: the capture date, and each date the task names worked out from it.
    (re.compile(rf"\d{{4}}-\d{{2}}-\d{{2}} \({_WEEKDAY}\)"), "<today>"),
    # A screenshot sent to Jev as an asset is named by its pixels' digest, which differs from run to run.
    (re.compile(r"\bscreenshot-[0-9a-f]{64}\b"), "screenshot-<image>"),
    # A capture time, should one reach a prompt.
    (re.compile(r"\b\d{4}-\d{2}-\d{2}T\d{2}:\d{2}:\d{2}(?:\.\d+)?(?:Z|[+-]\d{2}:?\d{2})?\b"), "<timestamp>"),
)
"""What varies between two runs that ask the same question, as the text that stands for it in a key."""


EMBEDDED_JSON = "<json>"
"""Marks a string that held JSON, so a prompt carrying a JSON document is keyed on the document, not its spelling."""


def canonical_text(text: str) -> str:
    for pattern, placeholder in CANONICAL_RULES:
        text = pattern.sub(placeholder, text)
    return text


def _embedded(text: str) -> Any | None:
    """The JSON document a string holds, when the whole string is one object or array."""
    stripped = text.strip()
    if not (stripped.startswith("{") and stripped.endswith("}")) and not (
        stripped.startswith("[") and stripped.endswith("]")
    ):
        return None
    try:
        return json.loads(stripped)
    except ValueError:
        return None


def canonical_value(value: Any) -> Any:
    """A JSON value as it is keyed.

    Every string passes through the rules, a string holding a JSON document is replaced by that document in
    canonical form, and an integral float is written as an integer (Python writes 1.0 where serde may write 1, and
    both are one number on the wire). List order is kept: an implementation that writes a set in another order
    sends the model another prompt, and that is a miss.
    """
    if isinstance(value, str):
        if value.startswith("data:image/"):
            # A screenshot differs in its pixels from run to run (antialiasing, a caret, a frame mid-paint), and
            # the text beside it already says which page it shows.
            return "<image>"
        document = _embedded(value)
        if document is not None:
            return {EMBEDDED_JSON: canonical_value(document)}
        return canonical_text(value)
    if isinstance(value, bool) or value is None or isinstance(value, int):
        return value
    if isinstance(value, float):
        return int(value) if value.is_integer() else value
    if isinstance(value, list):
        return [canonical_value(item) for item in value]
    if isinstance(value, dict):
        if value.get("type") == "image" and "data_base64" in value:
            # A screenshot asset's pixels, for the reason a data URL's are keyed as one image.
            value = {**value, "data_base64": "<image>"}
        return {canonical_text(str(key)): canonical_value(item) for key, item in value.items()}
    raise TypeError(f"not a JSON value: {type(value).__name__}")


TARGET_ID = re.compile(r"\b[0-9A-F]{32}\b")
"""A Chrome target id. Each browser makes up its own, and the agent offers tabs to Jev by id, so the ids are
numbered by first appearance in the body as the agent wrote it, before members are sorted (sorting first would
number them by the random ids themselves), and swapped back into the response (`translate_targets`)."""

NOTE_ID = re.compile(r"\b([0-9a-f]{64}:\d+:\d+):([0-9a-f]{16})(?::([0-9a-f]{16}))?\b")
"""A note id (`evidence_id` in `fastbrowse-agent`). Its fourth part digests the page's address, which holds the
fixture server's port, and an optional fifth part digests a control's frame, whose key Chrome makes up for a
cross-site frame. Both change every run, and the port rule cannot reach inside a digest, so every request citing a
note missed. The digests are numbered by first appearance, as target ids are, and swapped back into the response
(`translate_notes`). Numbering hides no change of control: every note the agent renders with a control writes that
control's dump beside its id (`control_context=`), and its source block follows from the span the id keeps, so a quote
moved to another control still changes the key."""


def _note_digests(match: re.Match[str]) -> list[str]:
    return [digest for digest in match.group(2, 3) if digest]


def _rewrite_note(match: re.Match[str], digests: dict[str, str]) -> str:
    return ":".join([match.group(1), *(digests.get(digest, digest) for digest in _note_digests(match))])


def _as_written(body: bytes | str | Any) -> str:
    if isinstance(body, bytes):
        return body.decode("utf-8", "replace")
    return body if isinstance(body, str) else json.dumps(body, ensure_ascii=False)


def target_ids(body: bytes | str | Any) -> list[str]:
    """The Chrome target ids a request names, in the order it first names them."""
    return list(dict.fromkeys(TARGET_ID.findall(_as_written(body))))


def note_digests(body: bytes | str | Any) -> list[str]:
    """The digests in the note ids a request names, in the order it first names them."""
    return list(dict.fromkeys(d for match in NOTE_ID.finditer(_as_written(body)) for d in _note_digests(match)))


def canonical_json(body: bytes | str | Any) -> str:
    """The body as one canonical JSON string. A body that is not JSON is canonicalized as text."""
    text = _as_written(body)
    numbers = {target: f"<target {n}>" for n, target in enumerate(target_ids(text), 1)}
    if numbers:
        text = TARGET_ID.sub(lambda match: numbers[match.group()], text)
    digests = {digest: f"<digest {n}>" for n, digest in enumerate(note_digests(text), 1)}
    if digests:
        text = NOTE_ID.sub(lambda match: _rewrite_note(match, digests), text)
    try:
        parsed = json.loads(text)
    except ValueError:
        return canonical_text(text)
    return json.dumps(canonical_value(parsed), sort_keys=True, separators=(",", ":"), ensure_ascii=False)


def translate_targets(response: str, recorded: Any, requested: Any) -> str:
    """A recorded response with the target ids of its request replaced by the ones the new request named."""
    swaps = dict(zip(target_ids(recorded), target_ids(requested), strict=False))
    if not swaps:
        return response
    return TARGET_ID.sub(lambda match: swaps.get(match.group(), match.group()), response)


def translate_notes(response: str, recorded: Any, requested: Any) -> str:
    """A recorded response with the note ids it cites rewritten to the digests the new request named, so a composed
    answer cites notes the replayed run holds."""
    swaps = dict(zip(note_digests(recorded), note_digests(requested), strict=False))
    if not swaps:
        return response
    return NOTE_ID.sub(lambda match: _rewrite_note(match, swaps), response)


def translate_origin(response: str, recorded_origin: str | None, requested_origin: str | None) -> str:
    """Replace the exact fixture origin in a recorded response, without touching other URLs or port-shaped text."""
    if not recorded_origin or not requested_origin or recorded_origin == requested_origin:
        return response
    escaped = re.escape(recorded_origin)
    return re.sub(rf"(?<![\w.@-]){escaped}(?![\w@])", requested_origin, response)


def translate_response_origin(response: str, recorded_origin: str | None, requested_origin: str | None) -> str:
    """Translate fixture URLs in JSON string values, retaining the original body when nothing changes."""
    try:
        decoded = json.loads(response)
    except (TypeError, ValueError):
        return translate_origin(response, recorded_origin, requested_origin)

    def visit(value: Any) -> tuple[Any, bool]:
        if isinstance(value, str):
            translated = translate_origin(value, recorded_origin, requested_origin)
            changed = translated != value
            try:
                embedded = json.loads(translated)
            except ValueError:
                return translated, changed
            if not isinstance(embedded, (dict, list)):
                return translated, changed
            nested, nested_changed = visit(embedded)
            if nested_changed:
                translated = json.dumps(nested, ensure_ascii=False, separators=(",", ":"))
                changed = True
            return translated, changed
        if isinstance(value, list):
            values = [visit(item) for item in value]
            return [item for item, _ in values], any(changed for _, changed in values)
        if isinstance(value, dict):
            values = {key: visit(item) for key, item in value.items()}
            return {key: item for key, (item, _) in values.items()}, any(changed for _, changed in values.values())
        return value, False

    translated, changed = visit(decoded)
    return json.dumps(translated, ensure_ascii=False, separators=(",", ":")) if changed else response


def request_key(path: str, body: bytes | str | Any) -> str:
    return hashlib.sha256(f"{path}\n{canonical_json(body)}".encode()).hexdigest()


def describe_request(path: str, body: Any) -> tuple[str, str | None]:
    """The purpose and model of a request, for a person reading a miss: the schema name for the LLM, the
    question ids for Jev."""
    if not isinstance(body, dict):
        return "unknown", None
    model = body.get("model") if isinstance(body.get("model"), str) else None
    if path.startswith(LLM_MOUNT):
        # Chat Completions names the schema in `response_format`, the Responses API in `text.format`.
        chat, responses = body.get("response_format"), body.get("text")
        if isinstance(chat, dict) and isinstance(chat.get("json_schema"), dict):
            name = chat["json_schema"].get("name")
        elif isinstance(responses, dict) and isinstance(responses.get("format"), dict):
            name = responses["format"].get("name")
        else:
            name = None
        return f"llm:{name or 'unknown'}", model
    questions = body.get("questions")
    names = sorted(questions) if isinstance(questions, dict) else []
    if isinstance(questions, list):
        names = sorted(str(q.get("id") or q.get("name") or "?") for q in questions if isinstance(q, dict))
    return f"jev:{','.join(names)}", model


def _pretty(body: Any) -> list[str]:
    keyed = canonical_json(body)
    try:
        return json.dumps(json.loads(keyed), sort_keys=True, indent=1, ensure_ascii=False).splitlines()
    except ValueError:
        return keyed.splitlines()


def miss_diff(body: Any, nearest: Any | None) -> str:
    """A unified diff from the nearest recorded body to the one that missed."""
    if nearest is None:
        return "(nothing recorded on this path)"
    return "\n".join(difflib.unified_diff(_pretty(nearest), _pretty(body), "recorded", "requested", n=2, lineterm=""))


def nearest_body(body: Any, candidates: Iterable[Any]) -> Any | None:
    """The candidate most like `body`, line by line. Ties keep the earliest, so the choice is stable."""
    target = _pretty(body)
    best, best_ratio = None, -1.0
    for candidate in candidates:
        matcher = difflib.SequenceMatcher(None, _pretty(candidate), target, autojunk=False)
        if matcher.real_quick_ratio() <= best_ratio or matcher.quick_ratio() <= best_ratio:
            continue
        ratio = matcher.ratio()
        if ratio > best_ratio:
            best, best_ratio = candidate, ratio
    return best


@dataclass
class Exchange:
    """One recorded request, as the agent sent it, and the response it got.

    The key is worked out again from the request on load, so a change to the canonical rules rekeys old cassettes. It
    is not stored: a stored hash is stale after such a change, and a secret scanner reads a `key` beside a hash as a
    credential.
    """

    key: str
    path: str
    purpose: str
    model: str | None
    request: Any
    status: int
    content_type: str
    body: str
    latency: float
    cost: float | None = None
    fixture_origin: str | None = None

    def to_json(self) -> dict[str, Any]:
        """The exchange as one line of a cassette: what a reviewer reads first (the question's purpose and model)
        comes first. The request keeps its keys as the agent wrote them: a request's key numbers its target ids by first
        appearance, so sorting them would rekey it."""
        return {
            "purpose": self.purpose,
            "model": self.model,
            "path": self.path,
            "status": self.status,
            "content_type": self.content_type,
            "latency": round(self.latency, 4),
            "cost": self.cost,
            "fixture_origin": self.fixture_origin,
            "request": self.request,
            "body": self.body,
        }

    @classmethod
    def from_json(cls, data: dict[str, Any]) -> Self:
        return cls(
            key=request_key(data["path"], data["request"]),
            path=data["path"],
            purpose=data["purpose"],
            model=data.get("model"),
            request=data["request"],
            status=data["status"],
            content_type=data["content_type"],
            body=data["body"],
            latency=data["latency"],
            cost=data.get("cost"),
            fixture_origin=data.get("fixture_origin"),
        )


@dataclass
class Miss:
    path: str
    purpose: str
    model: str | None
    key: str
    diff: str

    def to_json(self) -> dict[str, Any]:
        return {"path": self.path, "purpose": self.purpose, "model": self.model, "key": self.key, "diff": self.diff}


@dataclass
class Cassette:
    """Every exchange of one task, in the order the responses arrived.

    A cassette file is plain JSONL, so a diff shows which exchanges a change added or dropped, and a refill that appends
    a few exchanges changes the end of one file, which git stores as a delta against its earlier version. The order is
    kept, not sorted: the same request is served its responses in recorded order.

    An LLM request resends the screenshot of every earlier turn, so screenshots were most of a cassette's bytes while
    few were distinct (#1810). Each image a request carries is stored once, as `images/<sha256>.<ext>` beside the
    cassettes and shared by all of them, and the request names it (`IMAGE_REF`); loading puts the same text back.
    """

    task: str
    exchanges: list[Exchange] = field(default_factory=list[Exchange])
    meta: dict[str, Any] = field(default_factory=dict[str, Any])

    def save(self, path: Path) -> None:
        """Write the cassette, and each image it names that the shared image directory lacks."""
        images: dict[str, bytes] = {}
        lines = [json.dumps({"cassette": CASSETTE_VERSION, "task": self.task, **self.meta}, sort_keys=True)]
        for exchange in self.exchanges:
            data = exchange.to_json()
            data["request"] = store_images(data["request"], images)
            lines.append(json.dumps(data, ensure_ascii=False))
        stored = path.parent / IMAGES
        stored.mkdir(parents=True, exist_ok=True)
        for name, raw in images.items():
            if not (stored / name).exists():
                (stored / name).write_bytes(raw)
        path.write_text("\n".join(lines) + "\n", encoding="utf-8")

    @staticmethod
    def is_cassette(path: Path) -> bool:
        """Whether a JSONL file is a cassette, which opens with a head line naming its version, and not a run trace."""
        with path.open(encoding="utf-8") as lines:
            head = json.loads(next(lines, "null"))
        return isinstance(head, dict) and "cassette" in head

    @classmethod
    def load(cls, path: Path) -> Self:
        images: dict[str, str] = {}
        with path.open(encoding="utf-8") as lines:
            head = json.loads(next(lines))
            if head.get("cassette") != CASSETTE_VERSION:
                raise ValueError(f"{path}: cassette version {head.get('cassette')!r}, expected {CASSETTE_VERSION}")
            exchanges = []
            for line in lines:
                if line.strip():
                    data = json.loads(line)
                    data["request"] = restore_images(data["request"], path.parent / IMAGES, images)
                    exchanges.append(Exchange.from_json(data))
        task = head.pop("task")
        head.pop("cassette")
        return cls(task=task, exchanges=exchanges, meta=head)


IMAGES = "images"
"""The directory beside the cassettes that holds every image they name, each once."""

IMAGE_REF = "cassette_image"
"""The member of the object that stands for a stored image in a request: `{"cassette_image": "<sha256>.<ext>",
"prefix": "data:image/png;base64,"}`, read back as the prefix and the image's base64. The prefix is empty for a Jev
asset's bare `data_base64`."""

_DATA_URL = re.compile(r"(data:image/([a-z0-9.+-]+);base64,)(.+)", re.DOTALL)


def _image_ref(prefix: str, ext: str, payload: str, images: dict[str, bytes]) -> dict[str, str] | None:
    try:
        raw = base64.b64decode(payload, validate=True)
    except ValueError:
        return None
    if base64.b64encode(raw).decode() != payload:
        return None  # read back it would not be the same text, so it stays inline
    name = f"{hashlib.sha256(raw).hexdigest()}.{ext}"
    images[name] = raw
    return {IMAGE_REF: name, "prefix": prefix}


def store_images(value: Any, images: dict[str, bytes]) -> Any:
    """A request with each image it carries, in the two forms `canonical_value` keys as one image, replaced by a
    reference, and the image's bytes added to `images` by file name."""
    if isinstance(value, str):
        match = _DATA_URL.fullmatch(value)
        return (_image_ref(match[1], match[2], match[3], images) if match else None) or value
    if isinstance(value, list):
        return [store_images(item, images) for item in value]
    if isinstance(value, dict):
        if IMAGE_REF in value:
            raise ValueError(f"a request holds a `{IMAGE_REF}` member, which a cassette could not tell from an image")
        stored = {key: store_images(item, images) for key, item in value.items()}
        if value.get("type") == "image" and isinstance(value.get("data_base64"), str):
            ext = value.get("format") if isinstance(value.get("format"), str) else ""
            ref = _image_ref("", ext if re.fullmatch(r"[a-z0-9]+", ext) else "bin", value["data_base64"], images)
            if ref is not None:
                stored["data_base64"] = ref
        return stored
    return value


def restore_images(value: Any, directory: Path, cache: dict[str, str]) -> Any:
    """A stored request with each image reference read back into the text the agent sent."""
    if isinstance(value, list):
        return [restore_images(item, directory, cache) for item in value]
    if isinstance(value, dict):
        if IMAGE_REF in value:
            name = value[IMAGE_REF]
            if name not in cache:
                cache[name] = base64.b64encode((directory / name).read_bytes()).decode()
            return value["prefix"] + cache[name]
        return {key: restore_images(item, directory, cache) for key, item in value.items()}
    return value


def image_names(value: Any) -> Iterator[str]:
    """The image file names a stored request refers to."""
    if isinstance(value, list):
        for item in value:
            yield from image_names(item)
    elif isinstance(value, dict):
        if IMAGE_REF in value:
            yield value[IMAGE_REF]
        else:
            for item in value.values():
                yield from image_names(item)


def prune_images(cassettes: Path) -> None:
    """Remove each stored image no cassette in `cassettes` names. Images are shared, so a cassette that drops one
    cannot tell on its own whether another still needs it; recording a task again is what drops them."""
    stored = cassettes / IMAGES
    if not stored.is_dir():
        return
    named: set[str] = set()
    for path in cassettes.glob("*.jsonl"):
        with path.open(encoding="utf-8") as lines:
            next(lines, None)
            for line in lines:
                if line.strip():
                    named.update(image_names(json.loads(line)["request"]))
    for image in stored.iterdir():
        if image.name not in named:
            image.unlink()


def response_cost(body: str) -> float | None:
    """The dollars OpenRouter reported for a response, for Jev and the LLM alike."""
    try:
        usage = json.loads(body).get("usage")
        cost = usage.get("cost") if isinstance(usage, dict) else None
    except (ValueError, AttributeError):
        return None
    if not isinstance(cost, int | float) or isinstance(cost, bool):
        return None
    try:
        dollars = float(cost)
    except OverflowError:
        return None
    return dollars if math.isfinite(dollars) and dollars >= 0 else None


type Forward = Callable[[str, bytes], tuple[int, str, str]]
"""Send a request upstream: (path, body) to (status, content type, body)."""

BUDGET_STATUS = 402
"""The status a fill gets for a request it may no longer pay for: not one the clients retry."""


class Spend:
    """The dollars a record or fill may still spend, shared by every task it runs.

    It is checked before each request goes upstream, not only between tasks: one task's passes can cost more than
    the whole budget. A request's price is known only from its response, so the requests it pays for go upstream
    one at a time (`turn`), each checked against the price of every one before it; concurrent checks would each
    pass on a total that left out the others in flight. One response without a price ends the spending, since the
    total is then unknown. The limit is where spending stops, not a ceiling no request can cross: the provider takes
    no price cap per request, so the last one sent can take the total past it, by that one request's price.
    """

    def __init__(self, limit: float) -> None:
        self.limit = limit
        self.spent = 0.0
        self.unpriced = False
        self.turn = threading.Lock()
        """Held from the check before a paid request until its price is added."""

    def reached(self) -> bool:
        return self.unpriced or self.spent >= self.limit

    def add(self, dollars: float | None) -> None:
        if dollars is None:
            self.unpriced = True
        else:
            self.spent += dollars


def openrouter_forward(api_key: str, *, timeout: float = 120.0) -> Forward:
    """Forward to OpenRouter with the real key. The agent speaks to the proxy as it speaks to OpenRouter, provider
    routing included, so the body goes on as it is, but for usage accounting on Chat Completions, asked for so every
    response carries its cost; the key is computed from the body the agent sent.
    """
    client = httpx.Client(timeout=timeout)
    api_key = api_key.strip()  # an HTTP server sees the key without its padding, so that is what it can echo back

    def forward(path: str, body: bytes) -> tuple[int, str, str]:
        mount = next(m for m in UPSTREAMS if path.startswith(m + "/"))
        url = UPSTREAMS[mount] + path[len(mount) :]
        payload = json.loads(body)
        # Chat Completions reports cost only when asked; the Responses API always reports it and defines no `usage`.
        if path == LLM_MOUNT + "/chat/completions" and isinstance(payload, dict):
            payload.setdefault("usage", {"include": True})
        try:
            response = client.post(url, json=payload, headers={"Authorization": f"Bearer {api_key}"})
        except httpx.HTTPError as error:
            return 502, "application/json", json.dumps({"error": {"message": f"upstream: {type(error).__name__}"}})
        # The key never reaches the cassette, the report or the agent, even if upstream echoes it back in an error.
        text = response.text.replace(api_key, "[redacted]")
        return response.status_code, response.headers.get("content-type", "application/json"), text

    return forward


# A report line names why upstream refused; an error page (a gateway's HTML) is not a message, so it is cut here.
# This is output for a person reading the refill report, not anything a model reads or writes.
UPSTREAM_MESSAGE_REPORT_CHARS = 300


@dataclass(frozen=True)
class UpstreamError:
    """A response upstream refused: its status and the provider's own message, which names the cause (a key limit
    or an access refusal) that the status alone cannot."""

    status: int
    message: str

    @classmethod
    def of(cls, status: int, text: str) -> Self:
        try:
            body = json.loads(text)
        except ValueError:
            body = None
        error = body.get("error") if isinstance(body, dict) else None
        found = error.get("message") if isinstance(error, dict) else error
        message = " ".join((found if isinstance(found, str) else text).split())
        if len(message) > UPSTREAM_MESSAGE_REPORT_CHARS:
            message = message[:UPSTREAM_MESSAGE_REPORT_CHARS] + "..."
        return cls(status, message)


def upstream_refusals(entry: dict[str, Any]) -> str:
    """What a report entry says upstream refused: its statuses, then the providers' messages."""
    return f"{entry['upstream_errors']}: {'; '.join(entry['upstream_messages'])}"


class Proxy:
    """The local HTTP server the agent's model clients talk to, for one cassette.

    With `forward` and not `replay` it records: every request goes upstream. With `replay` and no `forward` it
    replays, and a request it has no response for is a miss. With both it fills: what it has is served, and a miss
    is sent upstream and added to the cassette, unless upstream refused it (`upstream_errors`): an error response is
    never recorded. With `spend`, a request is sent upstream only while the budget lasts (`budget_refusals`). Filling
    at zero latency records the path a run takes when every answer is instant, which a live recording cannot (see
    `bench.py` on the plan race).
    """

    def __init__(
        self,
        cassette: Cassette,
        *,
        forward: Forward | None = None,
        replay: bool = True,
        latency: Latency = Latency.ZERO,
        spend: Spend | None = None,
    ) -> None:
        if forward is None and not replay:
            raise ValueError("a proxy that neither replays nor forwards has nothing to answer with")
        self.cassette = cassette
        self._forward = forward
        self._spend = spend
        self._replay = replay
        self._latency = latency
        self._lock = threading.Lock()
        self._served: dict[str, int] = {}
        self._by_key: dict[str, list[Exchange]] = {}
        if replay:
            for exchange in cassette.exchanges:
                self._by_key.setdefault(exchange.key, []).append(exchange)
        self.misses: list[Miss] = []
        # Every request this run sent, beside the response it got, as trace lines: a cassette also keeps exchanges
        # the agent no longer sends, so measuring what a run sends reads these, not the cassette.
        self.sent: list[dict[str, Any]] = []
        self.requests = 0
        self.forwarded = 0
        self.upstream_errors: list[UpstreamError] = []
        self.budget_refusals = 0
        self._server: ThreadingHTTPServer | None = None
        self._fixture_origin: tuple[str, str] | None = None
        self._requested_origin: str | None = None
        self._recording = forward is not None and not replay

    @property
    def replays(self) -> bool:
        """Whether recorded responses are served: a replay or a fill, not a record."""
        return self._replay

    def set_fixture_origin(self, requested_origin: str) -> None:
        """Set the live fixture origin used when translating URLs in recorded model responses."""
        self._requested_origin = requested_origin
        if self._recording:
            with contextlib.suppress(ValueError, IndexError):
                self.cassette.meta["port"] = int(requested_origin.rsplit(":", 1)[1])
            return
        recorded_port = self.cassette.meta.get("recorded_port", self.cassette.meta.get("port"))
        if isinstance(recorded_port, int) and 0 < recorded_port <= 65535:
            self._fixture_origin = (f"http://127.0.0.1:{recorded_port}", requested_origin)

    def answer(self, path: str, raw: bytes) -> tuple[int, str, str, float]:
        """The response to one request, and how long to hold it before sending."""
        status, content_type, text, hold = self._answer(path, raw)
        try:
            request: Any = json.loads(raw)
        except ValueError:
            request = raw.decode("utf-8", "replace")
        try:
            response: Any = json.loads(text)
        except ValueError:
            response = text
        with self._lock:
            self.sent.append(
                {"event": "http", "path": path, "status": status, "request": request, "response": response}
            )
        return status, content_type, text, hold

    def _answer(self, path: str, raw: bytes) -> tuple[int, str, str, float]:
        try:
            body: Any = json.loads(raw)
        except ValueError:
            body = raw.decode("utf-8", "replace")
        key = request_key(path, body)
        purpose, model = describe_request(path, body)
        with self._lock:
            self.requests += 1
            stored = self._by_key.get(key) if self._replay else None
            if stored:
                index = self._served.get(key, 0)
                self._served[key] = index + 1
                exchange = stored[min(index, len(stored) - 1)]
                hold = exchange.latency if self._latency is Latency.RECORDED else 0.0
                text = translate_notes(translate_targets(exchange.body, exchange.request, body), exchange.request, body)
                if exchange.fixture_origin and self._requested_origin:
                    recorded, requested = exchange.fixture_origin, self._requested_origin
                    text = translate_response_origin(text, recorded, requested)
                elif self._fixture_origin:
                    recorded, requested = self._fixture_origin
                    text = translate_response_origin(text, recorded, requested)
                return exchange.status, exchange.content_type, text, hold
        if self._replay:
            nearest = nearest_body(body, (e.request for e in self.cassette.exchanges if e.path == path))
            miss = Miss(path=path, purpose=purpose, model=model, key=key, diff=miss_diff(body, nearest))
            with self._lock:
                self.misses.append(miss)
        if self._forward is None:
            message = f"replay miss: no recorded response for {purpose} ({model}) on {path}"
            return MISS_STATUS, "application/json", json.dumps({"error": {"message": message}}), 0.0
        spend = self._spend
        with spend.turn if spend is not None else contextlib.nullcontext():
            if spend is not None and spend.reached():
                with self._lock:
                    self.budget_refusals += 1
                why = "a response had no price" if spend.unpriced else f"${spend.spent:.4f} of ${spend.limit:.2f} spent"
                message = f"budget reached: {why}, so {purpose} ({model}) was not sent"
                return BUDGET_STATUS, "application/json", json.dumps({"error": {"message": message}}), 0.0
            started = time.monotonic()
            status, content_type, text = self._forward(path, raw)
            latency = time.monotonic() - started
            cost = response_cost(text)
            if spend is not None and 200 <= status < 300:
                spend.add(cost)
        if not 200 <= status < 300:
            # A provider's refusal (a 429, a 5xx) says nothing about what the model answers. Kept, a later replay
            # would serve it as the answer and never ask again (#1198); the agent still sees it, as it would live.
            with self._lock:
                self.upstream_errors.append(UpstreamError.of(status, text))
            return status, content_type, text, 0.0
        exchange = Exchange(
            key=key,
            path=path,
            purpose=purpose,
            model=model,
            request=body,
            status=status,
            content_type=content_type,
            body=text,
            latency=latency,
            cost=cost,
            fixture_origin=self._requested_origin,
        )
        with self._lock:
            self.forwarded += 1
            self.cassette.exchanges.append(exchange)
            if self._replay:
                self._by_key.setdefault(key, []).append(exchange)
                self._served[key] = self._served.get(key, 0) + 1
        return status, content_type, text, 0.0

    def unused(self) -> int:
        """Recorded responses no request asked for: the other half of a miss, or a hedge that never fired."""
        return sum(max(0, len(stored) - self._served.get(key, 0)) for key, stored in self._by_key.items())

    def __enter__(self) -> str:
        proxy = self

        class Handler(BaseHTTPRequestHandler):
            protocol_version = "HTTP/1.1"

            def log_message(self, format: str, *args: object) -> None:
                pass

            def do_POST(self) -> None:
                length = int(self.headers.get("Content-Length") or 0)
                raw = self.rfile.read(length)
                status, content_type, text, hold = proxy.answer(self.path, raw)
                if hold:
                    time.sleep(hold)
                payload = text.encode()
                self.send_response(status)
                self.send_header("Content-Type", content_type)
                self.send_header("Content-Length", str(len(payload)))
                self.end_headers()
                self.wfile.write(payload)

            def do_GET(self) -> None:
                # Receipts and price lists are looked up only on OpenRouter's own host, so a GET here is new.
                status, content_type, text, _ = proxy.answer(self.path, b"")
                payload = text.encode()
                self.send_response(status)
                self.send_header("Content-Type", content_type)
                self.send_header("Content-Length", str(len(payload)))
                self.end_headers()
                self.wfile.write(payload)

        class Server(ThreadingHTTPServer):
            daemon_threads = True

            def handle_error(self, request: Any, client_address: Any) -> None:
                # The agent drops the losing twin of a hedged call; its closed socket is expected, and the
                # response it would have read is recorded already.
                if not isinstance(sys.exception(), ConnectionError):
                    super().handle_error(request, client_address)

        self._server = Server(("127.0.0.1", 0), Handler)
        threading.Thread(target=self._server.serve_forever, name="fastbrowse-replay", daemon=True).start()
        return f"http://127.0.0.1:{self._server.server_port}"

    def __exit__(self, *exc: object) -> None:
        if self._server is not None:
            self._server.shutdown()
            self._server.server_close()
