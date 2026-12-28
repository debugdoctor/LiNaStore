package com.aimerick.linastore;

import java.io.IOException;
import java.net.URI;
import java.net.URLEncoder;
import java.net.http.HttpClient;
import java.net.http.HttpRequest;
import java.net.http.HttpResponse;
import java.nio.charset.StandardCharsets;
import java.security.MessageDigest;
import java.time.Duration;
import java.time.Instant;
import java.time.ZoneOffset;
import java.time.format.DateTimeFormatter;
import java.util.ArrayList;
import java.util.Comparator;
import java.util.List;
import java.util.Map;
import java.util.TreeMap;
import javax.crypto.Mac;
import javax.crypto.spec.SecretKeySpec;

/**
 * Lightweight S3 client for LiNaStore supporting basic object operations,
 * Multipart Upload, and standard AWS SigV4 Presigned URLs.
 */
public class LiNaS3Client {
    private static final DateTimeFormatter DATE_FMT =
        DateTimeFormatter.ofPattern("yyyyMMdd").withZone(ZoneOffset.UTC);
    private static final DateTimeFormatter AMZ_DATE_FMT =
        DateTimeFormatter.ofPattern("yyyyMMdd'T'HHmmss'Z'").withZone(ZoneOffset.UTC);

    public static class PartETag {
        public final int partNumber;
        public final String eTag;

        public PartETag(int partNumber, String eTag) {
            this.partNumber = partNumber;
            this.eTag = eTag;
        }
    }

    public static class PartInfo {
        public final int partNumber;
        public final String eTag;
        public final long size;

        public PartInfo(int partNumber, String eTag, long size) {
            this.partNumber = partNumber;
            this.eTag = eTag;
            this.size = size;
        }
    }

    private final String host;
    private final int port;
    private final String accessKey;
    private final String secretKey;
    private final String region;
    private final String scheme;
    private final HttpClient http;

    public LiNaS3Client(String host, int port) {
        this(host, port, null, null, "us-east-1", Duration.ofSeconds(30), "http");
    }

    public LiNaS3Client(String host, int port, String accessKey, String secretKey) {
        this(host, port, accessKey, secretKey, "us-east-1", Duration.ofSeconds(30), "http");
    }

    public LiNaS3Client(
        String host,
        int port,
        String accessKey,
        String secretKey,
        String region,
        Duration timeout,
        String scheme
    ) {
        this.host = host;
        this.port = port;
        this.accessKey = (accessKey == null || accessKey.isEmpty()) ? null : accessKey;
        this.secretKey = (secretKey == null || secretKey.isEmpty()) ? null : secretKey;
        this.region = (region == null || region.isEmpty()) ? "us-east-1" : region;
        this.scheme = (scheme == null || scheme.isEmpty()) ? "http" : scheme;
        this.http = HttpClient.newBuilder().connectTimeout(timeout).build();
    }

    private String hostHeader() {
        return host + ":" + port;
    }

    private static String normalizePath(String bucket, String key) {
        String k = key.startsWith("/") ? key.substring(1) : key;
        return "/" + bucket + "/" + k;
    }

    public String presignUrl(String method, String bucket, String key, long expiresSecs) {
        return presignUrl(method, bucket, key, expiresSecs, Instant.now());
    }

    public String presignUrl(String method, String bucket, String key, long expiresSecs, Instant now) {
        if (accessKey == null || secretKey == null) {
            throw new IllegalStateException("accessKey and secretKey are required to presign URLs");
        }
        String dateStamp = DATE_FMT.format(now);
        String amzDate = AMZ_DATE_FMT.format(now);
        String scope = dateStamp + "/" + region + "/s3/aws4_request";
        String credential = accessKey + "/" + scope;

        Map<String, String> params = new TreeMap<>();
        params.put("X-Amz-Algorithm", "AWS4-HMAC-SHA256");
        params.put("X-Amz-Credential", credential);
        params.put("X-Amz-Date", amzDate);
        params.put("X-Amz-Expires", Long.toString(expiresSecs));
        params.put("X-Amz-SignedHeaders", "host");

        StringBuilder cq = new StringBuilder();
        for (Map.Entry<String, String> e : params.entrySet()) {
            if (cq.length() > 0) cq.append('&');
            cq.append(awsUriEncode(e.getKey(), true))
              .append('=')
              .append(awsUriEncode(e.getValue(), true));
        }

        String path = normalizePath(bucket, key);
        String canonicalUri = awsUriEncode(path, false);
        String canonicalHeaders = "host:" + hostHeader() + "\n";
        String canonicalReq = method.toUpperCase() + "\n"
            + canonicalUri + "\n"
            + cq + "\n"
            + canonicalHeaders + "\n"
            + "host\n"
            + "UNSIGNED-PAYLOAD";

        String stringToSign = "AWS4-HMAC-SHA256\n" + amzDate + "\n" + scope + "\n"
            + sha256Hex(canonicalReq.getBytes(StandardCharsets.UTF_8));
        byte[] signingKey = deriveSigningKey(secretKey, dateStamp, region);
        String sig = toHex(hmacSha256(signingKey, stringToSign.getBytes(StandardCharsets.UTF_8)));

        return scheme + "://" + hostHeader() + path + "?" + cq + "&X-Amz-Signature=" + sig;
    }

    public String putObject(String bucket, String key, byte[] data) throws LiNaStoreClient.LiNaStoreException {
        HttpResponse<byte[]> resp = send("PUT", normalizePath(bucket, key), "", data, null);
        ensureStatus(resp, 200);
        return resp.headers().firstValue("etag").orElse("");
    }

    public byte[] getObject(String bucket, String key) throws LiNaStoreClient.LiNaStoreException {
        HttpResponse<byte[]> resp = send("GET", normalizePath(bucket, key), "", new byte[0], null);
        ensureStatus(resp, 200);
        return resp.body();
    }

    public void deleteObject(String bucket, String key) throws LiNaStoreClient.LiNaStoreException {
        HttpResponse<byte[]> resp = send("DELETE", normalizePath(bucket, key), "", new byte[0], null);
        if (resp.statusCode() < 200 || resp.statusCode() >= 300) {
            throw new LiNaStoreClient.LiNaStoreProtocolException(
                "S3 DELETE failed with HTTP " + resp.statusCode() + ": " + new String(resp.body(), StandardCharsets.UTF_8)
            );
        }
    }

    public String initiateMultipartUpload(String bucket, String key) throws LiNaStoreClient.LiNaStoreException {
        HttpResponse<byte[]> resp = send("POST", normalizePath(bucket, key), "uploads", new byte[0], null);
        ensureStatus(resp, 200);
        String xml = new String(resp.body(), StandardCharsets.UTF_8);
        String uploadId = extractTag(xml, "UploadId");
        if (uploadId == null || uploadId.isEmpty()) {
            throw new LiNaStoreClient.LiNaStoreProtocolException("Missing UploadId in response: " + xml);
        }
        return uploadId.trim();
    }

    public String uploadPart(String bucket, String key, String uploadId, int partNumber, byte[] data)
        throws LiNaStoreClient.LiNaStoreException {
        String query = "partNumber=" + partNumber + "&uploadId=" + awsUriEncode(uploadId, true);
        HttpResponse<byte[]> resp = send("PUT", normalizePath(bucket, key), query, data, null);
        ensureStatus(resp, 200);
        return resp.headers().firstValue("etag").orElse("");
    }

    public List<PartInfo> listParts(String bucket, String key, String uploadId)
        throws LiNaStoreClient.LiNaStoreException {
        String query = "uploadId=" + awsUriEncode(uploadId, true);
        HttpResponse<byte[]> resp = send("GET", normalizePath(bucket, key), query, new byte[0], null);
        ensureStatus(resp, 200);
        String xml = new String(resp.body(), StandardCharsets.UTF_8);

        List<PartInfo> parts = new ArrayList<>();
        int idx = 0;
        while (true) {
            int s = xml.indexOf("<Part>", idx);
            if (s < 0) break;
            int e = xml.indexOf("</Part>", s);
            if (e < 0) break;
            String block = xml.substring(s + 6, e);
            String numStr = extractTag(block, "PartNumber");
            String etag = extractTag(block, "ETag");
            String sizeStr = extractTag(block, "Size");
            if (numStr != null) {
                int num = Integer.parseInt(numStr.trim());
                long size = sizeStr == null ? 0L : Long.parseLong(sizeStr.trim());
                parts.add(new PartInfo(num, etag == null ? "" : etag.trim(), size));
            }
            idx = e + 7;
        }
        return parts;
    }

    public String completeMultipartUpload(String bucket, String key, String uploadId, List<PartETag> parts)
        throws LiNaStoreClient.LiNaStoreException {
        StringBuilder bodyXml = new StringBuilder("<CompleteMultipartUpload>");
        for (PartETag p : parts) {
            bodyXml.append("<Part><PartNumber>")
                .append(p.partNumber)
                .append("</PartNumber><ETag>")
                .append(p.eTag)
                .append("</ETag></Part>");
        }
        bodyXml.append("</CompleteMultipartUpload>");

        String query = "uploadId=" + awsUriEncode(uploadId, true);
        HttpResponse<byte[]> resp = send(
            "POST",
            normalizePath(bucket, key),
            query,
            bodyXml.toString().getBytes(StandardCharsets.UTF_8),
            "application/xml"
        );
        ensureStatus(resp, 200);
        String xml = new String(resp.body(), StandardCharsets.UTF_8);
        String etag = extractTag(xml, "ETag");
        return etag == null ? "" : etag.trim();
    }

    public void abortMultipartUpload(String bucket, String key, String uploadId)
        throws LiNaStoreClient.LiNaStoreException {
        String query = "uploadId=" + awsUriEncode(uploadId, true);
        HttpResponse<byte[]> resp = send("DELETE", normalizePath(bucket, key), query, new byte[0], null);
        if (resp.statusCode() != 200 && resp.statusCode() != 204) {
            throw new LiNaStoreClient.LiNaStoreProtocolException(
                "Abort multipart failed with HTTP " + resp.statusCode()
            );
        }
    }

    public String uploadMultipart(String bucket, String key, byte[] data, int partSize)
        throws LiNaStoreClient.LiNaStoreException {
        if (partSize <= 0) {
            throw new IllegalArgumentException("partSize must be positive");
        }
        String uploadId = initiateMultipartUpload(bucket, key);
        List<PartETag> uploaded = new ArrayList<>();
        try {
            int offset = 0;
            int partNumber = 1;
            do {
                int len = Math.min(partSize, data.length - offset);
                byte[] chunk = new byte[len];
                System.arraycopy(data, offset, chunk, 0, len);
                String etag = uploadPart(bucket, key, uploadId, partNumber, chunk);
                uploaded.add(new PartETag(partNumber, etag));
                offset += len;
                partNumber++;
            } while (offset < data.length);
            return completeMultipartUpload(bucket, key, uploadId, uploaded);
        } catch (RuntimeException | LiNaStoreClient.LiNaStoreException ex) {
            try {
                abortMultipartUpload(bucket, key, uploadId);
            } catch (Exception ignored) {
            }
            throw ex;
        }
    }

    private HttpResponse<byte[]> send(
        String method,
        String path,
        String query,
        byte[] body,
        String contentType
    ) throws LiNaStoreClient.LiNaStoreException {
        String target = (query == null || query.isEmpty())
            ? scheme + "://" + hostHeader() + path
            : scheme + "://" + hostHeader() + path + "?" + query;
        HttpRequest.Builder req = HttpRequest.newBuilder().uri(URI.create(target));
        if ("GET".equals(method) || "HEAD".equals(method) || "DELETE".equals(method)) {
            req.method(method, HttpRequest.BodyPublishers.noBody());
        } else {
            req.method(method, HttpRequest.BodyPublishers.ofByteArray(body));
        }
        if (contentType != null) {
            req.header("Content-Type", contentType);
        }

        if (accessKey != null && secretKey != null) {
            Instant now = Instant.now();
            String dateStamp = DATE_FMT.format(now);
            String amzDate = AMZ_DATE_FMT.format(now);
            String scope = dateStamp + "/" + region + "/s3/aws4_request";

            req.header("x-amz-date", amzDate);
            req.header("x-amz-content-sha256", "UNSIGNED-PAYLOAD");

            String signedHeaders = "host;x-amz-content-sha256;x-amz-date";
            String canonicalHeaders = "host:" + hostHeader() + "\n"
                + "x-amz-content-sha256:UNSIGNED-PAYLOAD\n"
                + "x-amz-date:" + amzDate + "\n";
            String canonicalReq = method.toUpperCase() + "\n"
                + awsUriEncode(path, false) + "\n"
                + canonicalQuery(query) + "\n"
                + canonicalHeaders + "\n"
                + signedHeaders + "\n"
                + "UNSIGNED-PAYLOAD";
            String stringToSign = "AWS4-HMAC-SHA256\n" + amzDate + "\n" + scope + "\n"
                + sha256Hex(canonicalReq.getBytes(StandardCharsets.UTF_8));
            byte[] signingKey = deriveSigningKey(secretKey, dateStamp, region);
            String sig = toHex(hmacSha256(signingKey, stringToSign.getBytes(StandardCharsets.UTF_8)));

            req.header(
                "Authorization",
                "AWS4-HMAC-SHA256 Credential=" + accessKey + "/" + scope
                    + ", SignedHeaders=" + signedHeaders + ", Signature=" + sig
            );
        }

        try {
            return http.send(req.build(), HttpResponse.BodyHandlers.ofByteArray());
        } catch (IOException e) {
            throw new LiNaStoreClient.LiNaStoreConnectionException("S3 HTTP request failed: " + target, e);
        } catch (InterruptedException e) {
            Thread.currentThread().interrupt();
            throw new LiNaStoreClient.LiNaStoreConnectionException("S3 HTTP request interrupted", e);
        }
    }

    private static void ensureStatus(HttpResponse<byte[]> resp, int expected)
        throws LiNaStoreClient.LiNaStoreProtocolException {
        if (resp.statusCode() != expected) {
            throw new LiNaStoreClient.LiNaStoreProtocolException(
                "S3 HTTP " + resp.statusCode() + ": " + new String(resp.body(), StandardCharsets.UTF_8)
            );
        }
    }

    private static String extractTag(String xml, String tag) {
        String open = "<" + tag + ">";
        String close = "</" + tag + ">";
        int s = xml.indexOf(open);
        if (s < 0) return null;
        s += open.length();
        int e = xml.indexOf(close, s);
        if (e < 0) return null;
        return xml.substring(s, e);
    }

    private static String canonicalQuery(String query) {
        if (query == null || query.isEmpty()) return "";
        List<String[]> pairs = new ArrayList<>();
        for (String item : query.split("&")) {
            if (item.isEmpty()) continue;
            int eq = item.indexOf('=');
            if (eq >= 0) {
                pairs.add(new String[] { item.substring(0, eq), item.substring(eq + 1) });
            } else {
                pairs.add(new String[] { item, "" });
            }
        }
        pairs.sort(Comparator.comparing((String[] a) -> a[0]).thenComparing(a -> a[1]));
        StringBuilder sb = new StringBuilder();
        for (String[] p : pairs) {
            if (sb.length() > 0) sb.append('&');
            sb.append(awsUriEncode(p[0], true)).append('=').append(awsUriEncode(p[1], true));
        }
        return sb.toString();
    }

    private static String awsUriEncode(String input, boolean encodeSlash) {
        StringBuilder out = new StringBuilder(input.length());
        for (byte b : input.getBytes(StandardCharsets.UTF_8)) {
            int ub = b & 0xFF;
            if ((ub >= 'A' && ub <= 'Z')
                || (ub >= 'a' && ub <= 'z')
                || (ub >= '0' && ub <= '9')
                || ub == '-' || ub == '_' || ub == '.' || ub == '~') {
                out.append((char) ub);
            } else if (ub == '/' && !encodeSlash) {
                out.append('/');
            } else {
                out.append(String.format("%%%02X", ub));
            }
        }
        return out.toString();
    }

    private static byte[] deriveSigningKey(String secretKey, String dateStamp, String region) {
        byte[] kDate = hmacSha256(("AWS4" + secretKey).getBytes(StandardCharsets.UTF_8), dateStamp.getBytes(StandardCharsets.UTF_8));
        byte[] kRegion = hmacSha256(kDate, region.getBytes(StandardCharsets.UTF_8));
        byte[] kService = hmacSha256(kRegion, "s3".getBytes(StandardCharsets.UTF_8));
        return hmacSha256(kService, "aws4_request".getBytes(StandardCharsets.UTF_8));
    }

    private static byte[] hmacSha256(byte[] key, byte[] data) {
        try {
            Mac mac = Mac.getInstance("HmacSHA256");
            mac.init(new SecretKeySpec(key, "HmacSHA256"));
            return mac.doFinal(data);
        } catch (Exception e) {
            throw new RuntimeException("HMAC-SHA256 unavailable", e);
        }
    }

    private static String sha256Hex(byte[] data) {
        try {
            MessageDigest md = MessageDigest.getInstance("SHA-256");
            return toHex(md.digest(data));
        } catch (Exception e) {
            throw new RuntimeException("SHA-256 unavailable", e);
        }
    }

    private static String toHex(byte[] bytes) {
        StringBuilder sb = new StringBuilder(bytes.length * 2);
        for (byte b : bytes) {
            sb.append(String.format("%02x", b & 0xFF));
        }
        return sb.toString();
    }

    @SuppressWarnings("unused")
    private static String unusedUrlEncode(String s) {
        return URLEncoder.encode(s, StandardCharsets.UTF_8);
    }
}
