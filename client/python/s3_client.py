from __future__ import annotations

import datetime as _dt
import hashlib
import hmac
import http.client
import urllib.parse
import xml.etree.ElementTree as ET
from typing import Dict, List, Optional, Tuple


def _aws_uri_encode(text: str, encode_slash: bool = True) -> str:
    safe = "-_.~" if encode_slash else "/-_.~"
    return urllib.parse.quote(text, safe=safe)


def _hmac_sha256(key: bytes, msg: bytes) -> bytes:
    return hmac.new(key, msg, hashlib.sha256).digest()


def _derive_signing_key(secret_key: str, date_stamp: str, region: str, service: str = "s3") -> bytes:
    k_date = _hmac_sha256(("AWS4" + secret_key).encode("utf-8"), date_stamp.encode("utf-8"))
    k_region = _hmac_sha256(k_date, region.encode("utf-8"))
    k_service = _hmac_sha256(k_region, service.encode("utf-8"))
    return _hmac_sha256(k_service, b"aws4_request")


def _canonical_query(query: str) -> str:
    if not query:
        return ""
    pairs: List[Tuple[str, str]] = []
    for item in query.split("&"):
        if not item:
            continue
        if "=" in item:
            k, v = item.split("=", 1)
            pairs.append((urllib.parse.unquote_plus(k), urllib.parse.unquote_plus(v)))
        else:
            pairs.append((urllib.parse.unquote_plus(item), ""))
    pairs.sort(key=lambda kv: (kv[0], kv[1]))
    return "&".join(f"{_aws_uri_encode(k, True)}={_aws_uri_encode(v, True)}" for k, v in pairs)


def _strip_ns(tag: str) -> str:
    return tag.split("}", 1)[-1] if "}" in tag else tag


class LiNaS3Error(Exception):
    def __init__(self, status: int, body: str):
        super().__init__(f"S3 HTTP {status}: {body}")
        self.status = status
        self.body = body


class LiNaS3Client:
    """Lightweight S3 client for LiNaStore (supports Multipart Upload & AWS SigV4 Presigned URLs)."""

    def __init__(
        self,
        host: str = "127.0.0.1",
        port: int = 8087,
        access_key: Optional[str] = None,
        secret_key: Optional[str] = None,
        region: str = "us-east-1",
        timeout: int = 30,
        scheme: str = "http",
    ):
        self.host = host
        self.port = port
        self.access_key = access_key
        self.secret_key = secret_key
        self.region = region
        self.timeout = timeout
        self.scheme = scheme

    @property
    def host_header(self) -> str:
        return f"{self.host}:{self.port}"

    def presign_url(
        self,
        method: str,
        bucket: str,
        key: str,
        expires_secs: int = 300,
        now: Optional[_dt.datetime] = None,
    ) -> str:
        if not self.access_key or not self.secret_key:
            raise ValueError("access_key and secret_key are required to presign URLs")

        dt = (now or _dt.datetime.now(_dt.timezone.utc)).astimezone(_dt.timezone.utc)
        date_stamp = dt.strftime("%Y%m%d")
        amz_date = dt.strftime("%Y%m%dT%H%M%SZ")
        scope = f"{date_stamp}/{self.region}/s3/aws4_request"
        credential = f"{self.access_key}/{scope}"

        path = f"/{bucket}/{key.lstrip('/')}"
        params = [
            ("X-Amz-Algorithm", "AWS4-HMAC-SHA256"),
            ("X-Amz-Credential", credential),
            ("X-Amz-Date", amz_date),
            ("X-Amz-Expires", str(expires_secs)),
            ("X-Amz-SignedHeaders", "host"),
        ]
        params.sort(key=lambda kv: kv[0])
        canon_query = "&".join(f"{_aws_uri_encode(k, True)}={_aws_uri_encode(v, True)}" for k, v in params)
        canon_uri = _aws_uri_encode(path, encode_slash=False)
        canon_headers = f"host:{self.host_header}\n"
        canon_req = f"{method.upper()}\n{canon_uri}\n{canon_query}\n{canon_headers}\nhost\nUNSIGNED-PAYLOAD"

        string_to_sign = (
            f"AWS4-HMAC-SHA256\n{amz_date}\n{scope}\n"
            + hashlib.sha256(canon_req.encode("utf-8")).hexdigest()
        )
        signing_key = _derive_signing_key(self.secret_key, date_stamp, self.region)
        sig = hmac.new(signing_key, string_to_sign.encode("utf-8"), hashlib.sha256).hexdigest()

        return f"{self.scheme}://{self.host_header}{path}?{canon_query}&X-Amz-Signature={sig}"

    def _sign_headers(self, method: str, path: str, query: str) -> Dict[str, str]:
        headers: Dict[str, str] = {"Host": self.host_header}
        if not self.access_key or not self.secret_key:
            return headers

        dt = _dt.datetime.now(_dt.timezone.utc)
        date_stamp = dt.strftime("%Y%m%d")
        amz_date = dt.strftime("%Y%m%dT%H%M%SZ")
        scope = f"{date_stamp}/{self.region}/s3/aws4_request"

        headers["x-amz-date"] = amz_date
        headers["x-amz-content-sha256"] = "UNSIGNED-PAYLOAD"

        signed_names = ["host", "x-amz-content-sha256", "x-amz-date"]
        canon_headers = (
            f"host:{self.host_header}\n"
            f"x-amz-content-sha256:UNSIGNED-PAYLOAD\n"
            f"x-amz-date:{amz_date}\n"
        )
        signed_headers_str = ";".join(signed_names)
        canon_req = (
            f"{method.upper()}\n"
            f"{_aws_uri_encode(path, encode_slash=False)}\n"
            f"{_canonical_query(query)}\n"
            f"{canon_headers}\n"
            f"{signed_headers_str}\n"
            f"UNSIGNED-PAYLOAD"
        )
        string_to_sign = (
            f"AWS4-HMAC-SHA256\n{amz_date}\n{scope}\n"
            + hashlib.sha256(canon_req.encode("utf-8")).hexdigest()
        )
        signing_key = _derive_signing_key(self.secret_key, date_stamp, self.region)
        sig = hmac.new(signing_key, string_to_sign.encode("utf-8"), hashlib.sha256).hexdigest()

        headers["Authorization"] = (
            f"AWS4-HMAC-SHA256 Credential={self.access_key}/{scope}, "
            f"SignedHeaders={signed_headers_str}, Signature={sig}"
        )
        return headers

    def _request(
        self,
        method: str,
        path: str,
        query: str = "",
        body: bytes = b"",
        extra_headers: Optional[Dict[str, str]] = None,
    ) -> Tuple[int, Dict[str, str], bytes]:
        headers = self._sign_headers(method, path, query)
        if body:
            headers["Content-Length"] = str(len(body))
        if extra_headers:
            headers.update(extra_headers)

        target = f"{path}?{query}" if query else path
        conn = (
            http.client.HTTPSConnection(self.host, self.port, timeout=self.timeout)
            if self.scheme == "https"
            else http.client.HTTPConnection(self.host, self.port, timeout=self.timeout)
        )
        try:
            conn.request(method, target, body=body, headers=headers)
            resp = conn.getresponse()
            resp_headers = {k.lower(): v for k, v in resp.getheaders()}
            resp_body = resp.read()
            return resp.status, resp_headers, resp_body
        finally:
            conn.close()

    def put_object(self, bucket: str, key: str, data: bytes) -> str:
        path = f"/{bucket}/{key.lstrip('/')}"
        status, headers, body = self._request("PUT", path, body=data)
        if not (200 <= status < 300):
            raise LiNaS3Error(status, body.decode("utf-8", errors="replace"))
        return headers.get("etag", "")

    def get_object(self, bucket: str, key: str) -> bytes:
        path = f"/{bucket}/{key.lstrip('/')}"
        status, _, body = self._request("GET", path)
        if not (200 <= status < 300):
            raise LiNaS3Error(status, body.decode("utf-8", errors="replace"))
        return body

    def delete_object(self, bucket: str, key: str) -> None:
        path = f"/{bucket}/{key.lstrip('/')}"
        status, _, body = self._request("DELETE", path)
        if not (200 <= status < 300):
            raise LiNaS3Error(status, body.decode("utf-8", errors="replace"))

    def initiate_multipart_upload(self, bucket: str, key: str) -> str:
        path = f"/{bucket}/{key.lstrip('/')}"
        status, _, body = self._request("POST", path, query="uploads")
        if status != 200:
            raise LiNaS3Error(status, body.decode("utf-8", errors="replace"))
        root = ET.fromstring(body)
        for child in root:
            if _strip_ns(child.tag) == "UploadId" and child.text:
                return child.text.strip()
        raise LiNaS3Error(status, "Missing UploadId in response")

    def upload_part(self, bucket: str, key: str, upload_id: str, part_number: int, data: bytes) -> str:
        path = f"/{bucket}/{key.lstrip('/')}"
        query = f"partNumber={part_number}&uploadId={urllib.parse.quote(upload_id, safe='')}"
        status, headers, body = self._request("PUT", path, query=query, body=data)
        if status != 200:
            raise LiNaS3Error(status, body.decode("utf-8", errors="replace"))
        return headers.get("etag", "")

    def list_parts(self, bucket: str, key: str, upload_id: str) -> List[Tuple[int, str, int]]:
        path = f"/{bucket}/{key.lstrip('/')}"
        query = f"uploadId={urllib.parse.quote(upload_id, safe='')}"
        status, _, body = self._request("GET", path, query=query)
        if status != 200:
            raise LiNaS3Error(status, body.decode("utf-8", errors="replace"))
        root = ET.fromstring(body)
        parts: List[Tuple[int, str, int]] = []
        for child in root:
            if _strip_ns(child.tag) == "Part":
                num, etag, size = 0, "", 0
                for f in child:
                    name = _strip_ns(f.tag)
                    if name == "PartNumber" and f.text:
                        num = int(f.text.strip())
                    elif name == "ETag" and f.text:
                        etag = f.text.strip()
                    elif name == "Size" and f.text:
                        size = int(f.text.strip())
                parts.append((num, etag, size))
        return parts

    def complete_multipart_upload(
        self,
        bucket: str,
        key: str,
        upload_id: str,
        parts: List[Tuple[int, str]],
    ) -> str:
        path = f"/{bucket}/{key.lstrip('/')}"
        query = f"uploadId={urllib.parse.quote(upload_id, safe='')}"
        parts_xml = "".join(
            f"<Part><PartNumber>{num}</PartNumber><ETag>{etag}</ETag></Part>"
            for num, etag in parts
        )
        payload = f"<CompleteMultipartUpload>{parts_xml}</CompleteMultipartUpload>".encode("utf-8")
        status, _, body = self._request(
            "POST",
            path,
            query=query,
            body=payload,
            extra_headers={"Content-Type": "application/xml"},
        )
        if status != 200:
            raise LiNaS3Error(status, body.decode("utf-8", errors="replace"))
        root = ET.fromstring(body)
        for child in root:
            if _strip_ns(child.tag) == "ETag" and child.text:
                return child.text.strip()
        return ""

    def abort_multipart_upload(self, bucket: str, key: str, upload_id: str) -> None:
        path = f"/{bucket}/{key.lstrip('/')}"
        query = f"uploadId={urllib.parse.quote(upload_id, safe='')}"
        status, _, body = self._request("DELETE", path, query=query)
        if status not in (200, 204):
            raise LiNaS3Error(status, body.decode("utf-8", errors="replace"))

    def upload_multipart(
        self,
        bucket: str,
        key: str,
        data: bytes,
        part_size: int = 5 * 1024 * 1024,
    ) -> str:
        if part_size <= 0:
            raise ValueError("part_size must be positive")
        upload_id = self.initiate_multipart_upload(bucket, key)
        uploaded: List[Tuple[int, str]] = []
        try:
            offset = 0
            part_num = 1
            while offset < len(data) or (len(data) == 0 and part_num == 1):
                chunk = data[offset : offset + part_size]
                etag = self.upload_part(bucket, key, upload_id, part_num, chunk)
                uploaded.append((part_num, etag))
                offset += len(chunk)
                part_num += 1
                if len(data) == 0:
                    break
            return self.complete_multipart_upload(bucket, key, upload_id, uploaded)
        except Exception:
            try:
                self.abort_multipart_upload(bucket, key, upload_id)
            except Exception:
                pass
            raise
