import base64
import hmac
import json
import math
import os
import re
import sqlite3
import threading
import time
from pathlib import Path

from alphaapi import Application, JsonResponse, path


POST_FIELDS = ("id", "body", "created_at", "author", "like_count")
POST_QUERY = """
    SELECT p.id, p.body, p.created_at, u.username,
           (SELECT count(*) FROM likes WHERE post_id = p.id)
    FROM posts AS p JOIN users AS u ON u.id = p.user_id
"""
FEED_QUERY = POST_QUERY + " ORDER BY p.created_at DESC, p.id DESC LIMIT 20"
GET_POST = POST_QUERY + " WHERE p.id = ?"
CREATE_POST = "INSERT INTO posts (user_id, body) VALUES (?, ?) RETURNING id, created_at"
LIKE_POST = """
    INSERT INTO likes (user_id, post_id) VALUES (?, ?)
    ON CONFLICT (user_id, post_id) DO NOTHING
"""
POST_EXISTS = "SELECT 1 FROM posts WHERE id = ?"
POSITIVE_INTEGER = re.compile(r"[0-9]+")
BASE64URL = re.compile(rb"[A-Za-z0-9_-]+")


class APIError(Exception):
    def __init__(self, status, message):
        self.status = status
        self.message = message


def positive_id(value):
    if isinstance(value, str) and POSITIVE_INTEGER.fullmatch(value):
        digits = value.lstrip("0")
        if 0 < len(digits) <= 19:
            number = int(digits)
            if number <= 2**63 - 1:
                return number
    return None


def decode_segment(segment):
    if not BASE64URL.fullmatch(segment):
        raise ValueError("Invalid base64url segment")
    return base64.urlsafe_b64decode(segment + b"=" * (-len(segment) % 4))


def reject_constant(value):
    raise ValueError(f"Invalid JSON constant: {value}")


def authenticate(request, secret):
    header = request.header("authorization", "")
    if not header.startswith("Bearer "):
        raise APIError(401, "missing bearer token")

    try:
        header_segment, payload_segment, signature_segment = header[7:].encode("ascii").split(b".")
        signature = decode_segment(signature_segment)
        expected = hmac.digest(secret, header_segment + b"." + payload_segment, "sha256")
        if not hmac.compare_digest(signature, expected):
            raise ValueError("Invalid signature")

        metadata = json.loads(decode_segment(header_segment), parse_constant=reject_constant)
        claims = json.loads(decode_segment(payload_segment), parse_constant=reject_constant)
        if not isinstance(metadata, dict) or metadata.get("alg") != "HS256":
            raise ValueError("Invalid algorithm")
        if not isinstance(claims, dict):
            raise ValueError("Invalid claims")
        expires = claims.get("exp")
        if type(expires) not in (int, float) or expires <= time.time():
            raise ValueError("Invalid expiration")
        if isinstance(expires, float) and not math.isfinite(expires):
            raise ValueError("Invalid expiration")
    except (ValueError, RecursionError):
        raise APIError(401, "invalid or expired token") from None

    user_id = positive_id(claims.get("sub"))
    username = claims.get("username")
    if user_id is None or not isinstance(username, str):
        raise APIError(401, "invalid token payload")
    return user_id, username


def post_body(request):
    try:
        data = json.loads(request.body.decode("utf-8"), parse_constant=reject_constant)
        body = data.get("body") if isinstance(data, dict) else None
        if isinstance(body, str):
            body.encode("utf-8")
    except (ValueError, RecursionError):
        raise APIError(400, "malformed JSON body") from None

    body = body.strip() if isinstance(body, str) else ""
    if not body:
        raise APIError(400, "body is required")
    if len(body) > 500:
        raise APIError(400, "body must be at most 500 characters")
    return body


def make_app(sqlite_path, secret):
    database_uri = Path(sqlite_path).resolve().as_uri() + "?mode=rw"
    connections = threading.local()
    started = time.monotonic()

    def database():
        connection = getattr(connections, "db", None)
        if connection is None:
            connection = sqlite3.connect(database_uri, uri=True, isolation_level=None)
            try:
                if connection.execute("PRAGMA journal_mode=WAL").fetchone()[0] != "wal":
                    raise sqlite3.OperationalError("Could not enable WAL")
                connection.execute("PRAGMA synchronous=NORMAL")
                connection.execute("PRAGMA foreign_keys=ON")
                connection.execute("PRAGMA cache_size=-16384")
                connection.execute("PRAGMA mmap_size=268435456")
            except sqlite3.Error:
                connection.close()
                raise
            connections.db = connection
        return connection

    def health(request):
        try:
            database().execute("SELECT 1").fetchone()
        except sqlite3.Error as error:
            return JsonResponse({"status": "degraded", "db": "unreachable", "error": str(error)}, status=503)
        return JsonResponse({"status": "ok", "db": "ok", "uptime_s": int(time.monotonic() - started)})

    def feed(request):
        posts = [dict(zip(POST_FIELDS, row)) for row in database().execute(FEED_QUERY)]
        return JsonResponse({"posts": posts})

    def get_post(request, post_id):
        post_id = positive_id(post_id)
        if post_id is None:
            raise APIError(400, "invalid post id")
        row = database().execute(GET_POST, (post_id,)).fetchone()
        if row is None:
            raise APIError(404, "post not found")
        return JsonResponse({"post": dict(zip(POST_FIELDS, row))})

    def create_post(request):
        if request.method != "POST":
            return not_found(request)
        user_id, username = authenticate(request, secret)
        body = post_body(request)
        # Exhaust RETURNING so SQLite finishes the autocommit before we respond.
        [(post_id, created_at)] = database().execute(CREATE_POST, (user_id, body)).fetchall()
        post = dict(zip(POST_FIELDS, (post_id, body, created_at, username, 0)))
        return JsonResponse({"post": post}, status=201)

    def like_post(request, post_id):
        if request.method != "POST":
            return not_found(request)
        user_id, _ = authenticate(request, secret)
        post_id = positive_id(post_id)
        if post_id is None:
            raise APIError(400, "invalid post id")

        connection = database()
        try:
            inserted = connection.execute(LIKE_POST, (user_id, post_id)).rowcount == 1
        except sqlite3.IntegrityError as error:
            if error.sqlite_errorcode == sqlite3.SQLITE_CONSTRAINT_FOREIGNKEY:
                if connection.execute(POST_EXISTS, (post_id,)).fetchone() is None:
                    raise APIError(404, "post not found") from None
            raise
        return JsonResponse(
            {"liked": True, "already_liked": not inserted, "post_id": post_id},
            status=201 if inserted else 200,
        )

    def not_found(request, unmatched=None):
        return JsonResponse({"error": "not found"}, status=404)

    app = Application(
        urlpatterns=[
            path("/health", health),
            path("/feed", feed),
            path("/posts", create_post),
            path("/posts/<str:post_id>", get_post),
            path("/posts/<str:post_id>/like", like_post),
            path("/", not_found),
            path("/<path:unmatched>", not_found),
        ],
        settings_config={"HTTP2_ENABLED": False},
    )

    @app.exception_handler(APIError)
    def report_api_error(request, error):
        return JsonResponse({"error": error.message}, status=error.status)

    @app.exception_handler(Exception)
    def report_internal_error(request, error):
        return JsonResponse({"error": "internal server error"}, status=500)

    return app


if __name__ == "__main__":
    make_app(os.environ["SQLITE_PATH"], os.environ["JWT_SECRET"].encode("utf-8")).run(
        host=os.environ.get("HOST", "127.0.0.1"),
        port=int(os.environ.get("PORT", "3000")),
        workers=1,
        access_log=False,
        max_body_size=16 * 1024,
    )
