from __future__ import annotations

import base64
import hmac
import json
import time

import pytest
from alphaapi import Application, Client, View, jwt_required, path

KEY = b"test-key-for-hs256-with-at-least-32-bytes"


def token(claims, *, key=KEY, header=None):
    def encode(value):
        return base64.urlsafe_b64encode(value).rstrip(b"=")

    header = {"alg": "HS256"} if header is None else header
    signed = encode(json.dumps(header).encode()) + b"." + encode(json.dumps(claims).encode())
    return (signed + b"." + encode(hmac.digest(key, signed, "sha256"))).decode()


def test_jwt_enforced_before_python_on_exact_and_parameterized_routes():
    calls = []

    def middleware(get_response):
        async def handler(request):
            calls.append(request.path)
            return await get_response(request)

        return handler

    @jwt_required(secret=KEY, issuer="issuer", audience="api")
    async def protected(request, item_id):
        return {"id": item_id, "claims": request.jwt_claims}

    @jwt_required(secret=KEY)
    def exact():
        return {"exact": True}

    def public(request):
        return {"claims": request.jwt_claims}

    app = Application(
        urlpatterns=[
            path("items/<int:item_id>/", protected),
            path("items/10/", public),
            path("items/20/", exact),
        ],
        middleware=[middleware],
    )
    now = int(time.time())
    claims = {"exp": now + 300, "nbf": now - 1, "iss": "issuer", "aud": ["api", "other"]}
    with Client(app) as client:
        invalid = [
            {},
            {"Authorization": "Basic abc"},
            {"Authorization": "Bearer broken"},
            {"Authorization": f"Bearer {token(claims, key=b'wrong')}"},
            {"Authorization": f"Bearer {token(claims, header={'alg': 'none'})}"},
        ]
        for changed_claims in [
            {key: value for key, value in claims.items() if key != "exp"},
            {**claims, "exp": now},
            {**claims, "nbf": now + 300},
            {**claims, "nbf": None},
            {**claims, "iss": "wrong"},
            {**claims, "aud": "wrong"},
        ]:
            invalid.append({"Authorization": f"Bearer {token(changed_claims)}"})
        for headers in invalid:
            response = client.get("/items/11/", headers=headers)
            assert response.status_code == 401
            assert response.headers["www-authenticate"] == "Bearer"
        assert client.get("/items/20/").status_code == 401
        assert client.head("/items/11/").status_code == 401
        assert calls == []

        response = client.get(
            "/items/11/", headers={"Authorization": f"bEaReR {token(claims)}"}
        )
        assert response.json() == {"id": 11, "claims": claims}
        assert client.get("/items/10/").json() == {"claims": None}
        exact_headers = {"Authorization": f"Bearer {token({'exp': now + 300})}"}
        assert client.get("/items/20/", headers=exact_headers).json() == {"exact": True}
        wrong_audience = {"Authorization": f"Bearer {token(claims)}"}
        assert client.get("/items/20/", headers=wrong_audience).status_code == 401


@pytest.mark.parametrize("secret", [KEY.decode(), "short", b"x"])
def test_jwt_class_and_configuration(secret):
    with pytest.raises(ValueError, match="must not be empty"):
        jwt_required(secret="")

    @jwt_required(secret=secret)
    class Protected(View):
        def get(self, request):
            return {"subject": request.jwt_claims["sub"]}

    app = Application(urlpatterns=[path("protected/", Protected)])
    with Client(app) as client:
        assert client.get("/protected/").status_code == 401
        key = secret.encode() if isinstance(secret, str) else secret
        signed = token({"exp": int(time.time()) + 300, "sub": "user"}, key=key)
        response = client.get("/protected/", headers={"Authorization": f"Bearer {signed}"})
        assert response.json() == {"subject": "user"}


def test_challenge_secret_length_is_accepted():
    key = b"twelve-dollar-challenge"

    @jwt_required(secret=key)
    def protected(request):
        return {"subject": request.jwt_claims["sub"]}

    app = Application(urlpatterns=[path("protected/", protected)])
    signed = token({"exp": int(time.time()) + 300, "sub": "user"}, key=key)
    with Client(app) as client:
        response = client.get("/protected/", headers={"Authorization": f"Bearer {signed}"})
    assert response.json() == {"subject": "user"}


def test_custom_jwt_error_messages():
    key = b"twelve-dollar-challenge"

    @jwt_required(
        secret=key,
        missing_error="missing bearer token",
        invalid_error="invalid or expired token",
    )
    def protected():
        return {"ok": True}

    app = Application(urlpatterns=[path("protected/", protected)])
    with Client(app) as client:
        missing = client.get("/protected/")
        invalid = client.get("/protected/", headers={"Authorization": "Bearer broken"})
    assert missing.status_code == 401
    assert missing.json() == {"error": "missing bearer token"}
    assert missing.headers["www-authenticate"] == "Bearer"
    assert invalid.status_code == 401
    assert invalid.json() == {"error": "invalid or expired token"}
    assert invalid.headers["www-authenticate"] == "Bearer"
