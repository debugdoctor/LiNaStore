#include "linaclient.h"

#include <ctype.h>
#include <openssl/hmac.h>
#include <openssl/sha.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>

static char* dup_str(const char* s) {
    if (!s) return NULL;
    size_t n = strlen(s);
    char* out = (char*)malloc(n + 1);
    if (!out) return NULL;
    memcpy(out, s, n + 1);
    return out;
}

static void sha256_hex_buf(const uint8_t* data, size_t len, char out[65]) {
    uint8_t digest[SHA256_DIGEST_LENGTH];
    SHA256(data, len, digest);
    for (size_t i = 0; i < SHA256_DIGEST_LENGTH; ++i) {
        snprintf(out + i * 2, 3, "%02x", digest[i]);
    }
    out[64] = '\0';
}

static void hmac_sha256_raw(const uint8_t* key, size_t key_len, const uint8_t* data, size_t data_len, uint8_t out[32]) {
    unsigned int out_len = 32;
    HMAC(EVP_sha256(), key, (int)key_len, data, data_len, out, &out_len);
}

static void derive_signing_key(const char* secret, const char* date_stamp, const char* region, uint8_t out[32]) {
    size_t slen = strlen(secret);
    char* k_secret = (char*)malloc(4 + slen + 1);
    memcpy(k_secret, "AWS4", 4);
    memcpy(k_secret + 4, secret, slen + 1);

    uint8_t k_date[32], k_region[32], k_service[32];
    hmac_sha256_raw((uint8_t*)k_secret, 4 + slen, (const uint8_t*)date_stamp, strlen(date_stamp), k_date);
    free(k_secret);
    hmac_sha256_raw(k_date, 32, (const uint8_t*)region, strlen(region), k_region);
    hmac_sha256_raw(k_region, 32, (const uint8_t*)"s3", 2, k_service);
    hmac_sha256_raw(k_service, 32, (const uint8_t*)"aws4_request", 12, out);
}

static char* aws_uri_encode(const char* input, int encode_slash) {
    size_t len = strlen(input);
    char* out = (char*)malloc(len * 3 + 1);
    if (!out) return NULL;
    size_t j = 0;
    for (size_t i = 0; i < len; ++i) {
        unsigned char c = (unsigned char)input[i];
        if ((c >= 'A' && c <= 'Z') || (c >= 'a' && c <= 'z') || (c >= '0' && c <= '9')
            || c == '-' || c == '_' || c == '.' || c == '~') {
            out[j++] = (char)c;
        } else if (c == '/' && !encode_slash) {
            out[j++] = '/';
        } else {
            snprintf(out + j, 4, "%%%02X", c);
            j += 3;
        }
    }
    out[j] = '\0';
    return out;
}

static char* build_s3_path(const char* bucket, const char* key) {
    while (*key == '/') key++;
    size_t bl = strlen(bucket);
    size_t kl = strlen(key);
    char* path = (char*)malloc(1 + bl + 1 + kl + 1);
    if (!path) return NULL;
    snprintf(path, 1 + bl + 1 + kl + 1, "/%s/%s", bucket, key);
    return path;
}

static void canonical_query_str(const char* query, char* out, size_t out_cap) {
    out[0] = '\0';
    if (!query || !query[0]) return;

    // Split up to 16 query pairs and sort lexicographically by key.
    typedef struct { char* k; char* v; } Pair;
    Pair pairs[16];
    size_t count = 0;

    char* copy = dup_str(query);
    char* tok = copy;
    while (tok && *tok && count < 16) {
        char* amp = strchr(tok, '&');
        if (amp) *amp = '\0';
        char* eq = strchr(tok, '=');
        if (eq) {
            *eq = '\0';
            pairs[count].k = aws_uri_encode(tok, 1);
            pairs[count].v = aws_uri_encode(eq + 1, 1);
        } else {
            pairs[count].k = aws_uri_encode(tok, 1);
            pairs[count].v = dup_str("");
        }
        count++;
        tok = amp ? amp + 1 : NULL;
    }
    free(copy);

    for (size_t i = 0; i < count; ++i) {
        for (size_t j = i + 1; j < count; ++j) {
            if (strcmp(pairs[i].k, pairs[j].k) > 0) {
                Pair tmp = pairs[i];
                pairs[i] = pairs[j];
                pairs[j] = tmp;
            }
        }
    }

    size_t pos = 0;
    for (size_t i = 0; i < count; ++i) {
        if (i > 0 && pos + 1 < out_cap) out[pos++] = '&';
        int n = snprintf(out + pos, out_cap - pos, "%s=%s", pairs[i].k, pairs[i].v);
        if (n > 0) pos += (size_t)n;
        free(pairs[i].k);
        free(pairs[i].v);
    }
}

static SOCKET open_tcp(const char* host, int port) {
    struct addrinfo hints, *res = NULL;
    memset(&hints, 0, sizeof(hints));
    hints.ai_family = AF_INET;
    hints.ai_socktype = SOCK_STREAM;
    char port_str[16];
    snprintf(port_str, sizeof(port_str), "%d", port);
    if (getaddrinfo(host, port_str, &hints, &res) != 0 || !res) {
        return INVALID_SOCKET;
    }
    SOCKET s = socket(res->ai_family, res->ai_socktype, res->ai_protocol);
    if (s != INVALID_SOCKET) {
        if (connect(s, res->ai_addr, res->ai_addrlen) != 0) {
            close(s);
            s = INVALID_SOCKET;
        }
    }
    freeaddrinfo(res);
    return s;
}

static int send_buf(SOCKET s, const char* buf, size_t len) {
    size_t off = 0;
    while (off < len) {
        ssize_t n = send(s, buf + off, len - off, 0);
        if (n <= 0) return 0;
        off += (size_t)n;
    }
    return 1;
}

static int starts_with_ci(const char* s, const char* prefix) {
    while (*prefix) {
        if (tolower((unsigned char)*s) != tolower((unsigned char)*prefix)) return 0;
        s++;
        prefix++;
    }
    return 1;
}

typedef struct {
    int status;
    char etag[128];
    char* body;
    size_t body_len;
} HttpResponse;

static HttpResponse s3_http_request(
    const LiNaS3Client* client,
    const char* method,
    const char* path,
    const char* query,
    const char* body,
    size_t body_len,
    const char* content_type
) {
    HttpResponse resp;
    memset(&resp, 0, sizeof(resp));

    SOCKET s = open_tcp(client->host, client->port);
    if (s == INVALID_SOCKET) return resp;

    char auth_hdr[512] = {0};
    char amz_date[32] = {0};
    if (client->access_key && client->secret_key) {
        time_t now_t = time(NULL);
        struct tm tm_utc;
        gmtime_r(&now_t, &tm_utc);
        char date_stamp[16];
        strftime(date_stamp, sizeof(date_stamp), "%Y%m%d", &tm_utc);
        strftime(amz_date, sizeof(amz_date), "%Y%m%dT%H%M%SZ", &tm_utc);

        char* canon_uri = aws_uri_encode(path, 0);
        char canon_q[1024];
        canonical_query_str(query, canon_q, sizeof(canon_q));

        char canon_req[2048];
        snprintf(
            canon_req,
            sizeof(canon_req),
            "%s\n%s\n%s\nhost:%s:%d\nx-amz-content-sha256:UNSIGNED-PAYLOAD\nx-amz-date:%s\n\nhost;x-amz-content-sha256;x-amz-date\nUNSIGNED-PAYLOAD",
            method, canon_uri, canon_q, client->host, client->port, amz_date
        );
        free(canon_uri);

        char req_hash[65];
        sha256_hex_buf((const uint8_t*)canon_req, strlen(canon_req), req_hash);
        char scope[128];
        snprintf(scope, sizeof(scope), "%s/%s/s3/aws4_request", date_stamp, client->region);
        char sts[256];
        snprintf(sts, sizeof(sts), "AWS4-HMAC-SHA256\n%s\n%s\n%s", amz_date, scope, req_hash);

        uint8_t sk[32], sig_raw[32];
        derive_signing_key(client->secret_key, date_stamp, client->region, sk);
        hmac_sha256_raw(sk, 32, (const uint8_t*)sts, strlen(sts), sig_raw);
        char sig_hex[65];
        for (int i = 0; i < 32; ++i) snprintf(sig_hex + i * 2, 3, "%02x", sig_raw[i]);

        snprintf(
            auth_hdr,
            sizeof(auth_hdr),
            "x-amz-date: %s\r\nx-amz-content-sha256: UNSIGNED-PAYLOAD\r\nAuthorization: AWS4-HMAC-SHA256 Credential=%s/%s, SignedHeaders=host;x-amz-content-sha256;x-amz-date, Signature=%s\r\n",
            amz_date, client->access_key, scope, sig_hex
        );
    }

    char ct_hdr[128] = {0};
    if (content_type && content_type[0]) {
        snprintf(ct_hdr, sizeof(ct_hdr), "Content-Type: %s\r\n", content_type);
    }

    char req_hdr[2048];
    int hlen = snprintf(
        req_hdr,
        sizeof(req_hdr),
        "%s %s%s%s HTTP/1.1\r\nHost: %s:%d\r\nContent-Length: %zu\r\nConnection: close\r\n%s%s\r\n",
        method,
        path,
        (query && query[0]) ? "?" : "",
        (query && query[0]) ? query : "",
        client->host,
        client->port,
        body_len,
        ct_hdr,
        auth_hdr
    );

    if (!send_buf(s, req_hdr, (size_t)hlen) || (body_len > 0 && !send_buf(s, body, body_len))) {
        close(s);
        return resp;
    }

    size_t cap = 4096, len = 0;
    char* raw = (char*)malloc(cap);
    for (;;) {
        if (len + 4096 > cap) {
            cap *= 2;
            raw = (char*)realloc(raw, cap);
        }
        ssize_t n = recv(s, raw + len, cap - len - 1, 0);
        if (n <= 0) break;
        len += (size_t)n;
    }
    raw[len] = '\0';
    close(s);

    char* hdr_end = strstr(raw, "\r\n\r\n");
    if (!hdr_end) {
        free(raw);
        return resp;
    }
    *hdr_end = '\0';
    char* body_start = hdr_end + 4;
    size_t actual_body_len = len - (size_t)(body_start - raw);

    char* sp = strchr(raw, ' ');
    if (sp) resp.status = atoi(sp + 1);

    // Case-insensitive scan for ETag header.
    for (char* line = raw; line && *line;) {
        char* next = strstr(line, "\r\n");
        if (next) *next = '\0';
        if (starts_with_ci(line, "etag:")) {
            const char* v = line + 5;
            while (*v == ' ' || *v == '\t') v++;
            snprintf(resp.etag, sizeof(resp.etag), "%s", v);
        }
        line = next ? next + 2 : NULL;
    }

    resp.body_len = actual_body_len;
    resp.body = (char*)malloc(actual_body_len + 1);
    memcpy(resp.body, body_start, actual_body_len);
    resp.body[actual_body_len] = '\0';
    free(raw);
    return resp;
}

static char* extract_xml_tag(const char* xml, const char* tag) {
    char open[64], close[64];
    snprintf(open, sizeof(open), "<%s>", tag);
    snprintf(close, sizeof(close), "</%s>", tag);
    const char* s = strstr(xml, open);
    if (!s) return NULL;
    s += strlen(open);
    const char* e = strstr(s, close);
    if (!e) return NULL;
    size_t n = (size_t)(e - s);
    char* out = (char*)malloc(n + 1);
    memcpy(out, s, n);
    out[n] = '\0';
    return out;
}

LiNaS3Client* lina_s3_client_init(
    const char* host,
    int port,
    const char* access_key,
    const char* secret_key,
    const char* region
) {
    LiNaS3Client* c = (LiNaS3Client*)calloc(1, sizeof(LiNaS3Client));
    if (!c) return NULL;
    c->host = dup_str(host ? host : "127.0.0.1");
    c->port = port;
    c->access_key = (access_key && access_key[0]) ? dup_str(access_key) : NULL;
    c->secret_key = (secret_key && secret_key[0]) ? dup_str(secret_key) : NULL;
    c->region = dup_str((region && region[0]) ? region : "us-east-1");
    return c;
}

void lina_s3_client_cleanup(LiNaS3Client* client) {
    if (!client) return;
    free(client->host);
    free(client->access_key);
    free(client->secret_key);
    free(client->region);
    free(client);
}

char* lina_s3_presign_url(
    const LiNaS3Client* client,
    const char* method,
    const char* bucket,
    const char* key,
    uint64_t expires_secs
) {
    if (!client || !client->access_key || !client->secret_key) return NULL;

    time_t now_t = time(NULL);
    struct tm tm_utc;
    gmtime_r(&now_t, &tm_utc);
    char date_stamp[16], amz_date[32];
    strftime(date_stamp, sizeof(date_stamp), "%Y%m%d", &tm_utc);
    strftime(amz_date, sizeof(amz_date), "%Y%m%dT%H%M%SZ", &tm_utc);

    char scope[128], cred[256];
    snprintf(scope, sizeof(scope), "%s/%s/s3/aws4_request", date_stamp, client->region);
    snprintf(cred, sizeof(cred), "%s/%s", client->access_key, scope);

    char* enc_cred = aws_uri_encode(cred, 1);
    char canon_q[1024];
    snprintf(
        canon_q,
        sizeof(canon_q),
        "X-Amz-Algorithm=AWS4-HMAC-SHA256&X-Amz-Credential=%s&X-Amz-Date=%s&X-Amz-Expires=%llu&X-Amz-SignedHeaders=host",
        enc_cred, amz_date, (unsigned long long)expires_secs
    );
    free(enc_cred);

    char* path = build_s3_path(bucket, key);
    char* canon_uri = aws_uri_encode(path, 0);
    char canon_req[2048];
    snprintf(
        canon_req,
        sizeof(canon_req),
        "%s\n%s\n%s\nhost:%s:%d\n\nhost\nUNSIGNED-PAYLOAD",
        method, canon_uri, canon_q, client->host, client->port
    );
    free(canon_uri);

    char req_hash[65];
    sha256_hex_buf((const uint8_t*)canon_req, strlen(canon_req), req_hash);
    char sts[256];
    snprintf(sts, sizeof(sts), "AWS4-HMAC-SHA256\n%s\n%s\n%s", amz_date, scope, req_hash);

    uint8_t sk[32], sig_raw[32];
    derive_signing_key(client->secret_key, date_stamp, client->region, sk);
    hmac_sha256_raw(sk, 32, (const uint8_t*)sts, strlen(sts), sig_raw);
    char sig_hex[65];
    for (int i = 0; i < 32; ++i) snprintf(sig_hex + i * 2, 3, "%02x", sig_raw[i]);

    size_t out_cap = 2048;
    char* url = (char*)malloc(out_cap);
    snprintf(url, out_cap, "http://%s:%d%s?%s&X-Amz-Signature=%s", client->host, client->port, path, canon_q, sig_hex);
    free(path);
    return url;
}

LiNaResult lina_s3_put_object(
    const LiNaS3Client* client,
    const char* bucket,
    const char* key,
    const char* data,
    size_t data_len
) {
    LiNaResult res = { .status = false };
    char* path = build_s3_path(bucket, key);
    HttpResponse r = s3_http_request(client, "PUT", path, "", data, data_len, NULL);
    free(path);
    if (r.status >= 200 && r.status < 300) {
        res.status = true;
        res.payload.data = dup_str(r.etag);
    } else {
        char* msg = (char*)malloc(MAX_MSG_LEN);
        snprintf(msg, MAX_MSG_LEN, "S3 PUT failed: HTTP %d", r.status);
        res.payload.message = msg;
    }
    free(r.body);
    return res;
}

LiNaS3GetResult lina_s3_get_object(
    const LiNaS3Client* client,
    const char* bucket,
    const char* key
) {
    LiNaS3GetResult res;
    memset(&res, 0, sizeof(res));
    char* path = build_s3_path(bucket, key);
    HttpResponse r = s3_http_request(client, "GET", path, "", NULL, 0, NULL);
    free(path);
    if (r.status >= 200 && r.status < 300) {
        res.status = true;
        res.data = r.body;
        res.data_len = r.body_len;
    } else {
        char* msg = (char*)malloc(MAX_MSG_LEN);
        snprintf(msg, MAX_MSG_LEN, "S3 GET failed: HTTP %d", r.status);
        res.message = msg;
        free(r.body);
    }
    return res;
}

void lina_s3_free_get_result(LiNaS3GetResult* res) {
    if (!res) return;
    free(res->data);
    free(res->message);
    res->data = NULL;
    res->message = NULL;
    res->data_len = 0;
}

LiNaResult lina_s3_delete_object(
    const LiNaS3Client* client,
    const char* bucket,
    const char* key
) {
    LiNaResult res = { .status = false };
    char* path = build_s3_path(bucket, key);
    HttpResponse r = s3_http_request(client, "DELETE", path, "", NULL, 0, NULL);
    free(path);
    free(r.body);
    if (r.status >= 200 && r.status < 300) {
        res.status = true;
    } else {
        char* msg = (char*)malloc(MAX_MSG_LEN);
        snprintf(msg, MAX_MSG_LEN, "S3 DELETE failed: HTTP %d", r.status);
        res.payload.message = msg;
    }
    return res;
}

LiNaResult lina_s3_initiate_multipart(
    const LiNaS3Client* client,
    const char* bucket,
    const char* key
) {
    LiNaResult res = { .status = false };
    char* path = build_s3_path(bucket, key);
    HttpResponse r = s3_http_request(client, "POST", path, "uploads", NULL, 0, NULL);
    free(path);
    if (r.status == 200 && r.body) {
        char* uid = extract_xml_tag(r.body, "UploadId");
        if (uid) {
            res.status = true;
            res.payload.data = uid;
            free(r.body);
            return res;
        }
    }
    char* msg = (char*)malloc(MAX_MSG_LEN);
    snprintf(msg, MAX_MSG_LEN, "S3 InitiateMultipart failed: HTTP %d", r.status);
    res.payload.message = msg;
    free(r.body);
    return res;
}

LiNaResult lina_s3_upload_part(
    const LiNaS3Client* client,
    const char* bucket,
    const char* key,
    const char* upload_id,
    uint32_t part_number,
    const char* data,
    size_t data_len
) {
    LiNaResult res = { .status = false };
    char* path = build_s3_path(bucket, key);
    char query[256];
    snprintf(query, sizeof(query), "partNumber=%u&uploadId=%s", part_number, upload_id);
    HttpResponse r = s3_http_request(client, "PUT", path, query, data, data_len, NULL);
    free(path);
    free(r.body);
    if (r.status == 200) {
        res.status = true;
        res.payload.data = dup_str(r.etag);
    } else {
        char* msg = (char*)malloc(MAX_MSG_LEN);
        snprintf(msg, MAX_MSG_LEN, "S3 UploadPart failed: HTTP %d", r.status);
        res.payload.message = msg;
    }
    return res;
}

LiNaResult lina_s3_complete_multipart(
    const LiNaS3Client* client,
    const char* bucket,
    const char* key,
    const char* upload_id,
    const uint32_t* part_numbers,
    const char** etags,
    size_t part_count
) {
    LiNaResult res = { .status = false };
    size_t xml_cap = 128 + part_count * 128;
    char* xml = (char*)malloc(xml_cap);
    size_t pos = (size_t)snprintf(xml, xml_cap, "<CompleteMultipartUpload>");
    for (size_t i = 0; i < part_count; ++i) {
        pos += (size_t)snprintf(
            xml + pos,
            xml_cap - pos,
            "<Part><PartNumber>%u</PartNumber><ETag>%s</ETag></Part>",
            part_numbers[i],
            etags[i]
        );
    }
    pos += (size_t)snprintf(xml + pos, xml_cap - pos, "</CompleteMultipartUpload>");

    char* path = build_s3_path(bucket, key);
    char query[256];
    snprintf(query, sizeof(query), "uploadId=%s", upload_id);
    HttpResponse r = s3_http_request(client, "POST", path, query, xml, pos, "application/xml");
    free(path);
    free(xml);

    if (r.status == 200) {
        res.status = true;
        res.payload.data = r.body ? extract_xml_tag(r.body, "ETag") : NULL;
    } else {
        char* msg = (char*)malloc(MAX_MSG_LEN);
        snprintf(msg, MAX_MSG_LEN, "S3 CompleteMultipart failed: HTTP %d", r.status);
        res.payload.message = msg;
    }
    free(r.body);
    return res;
}

LiNaResult lina_s3_abort_multipart(
    const LiNaS3Client* client,
    const char* bucket,
    const char* key,
    const char* upload_id
) {
    LiNaResult res = { .status = false };
    char* path = build_s3_path(bucket, key);
    char query[256];
    snprintf(query, sizeof(query), "uploadId=%s", upload_id);
    HttpResponse r = s3_http_request(client, "DELETE", path, query, NULL, 0, NULL);
    free(path);
    free(r.body);
    if (r.status == 200 || r.status == 204) {
        res.status = true;
    } else {
        char* msg = (char*)malloc(MAX_MSG_LEN);
        snprintf(msg, MAX_MSG_LEN, "S3 AbortMultipart failed: HTTP %d", r.status);
        res.payload.message = msg;
    }
    return res;
}

LiNaResult lina_s3_multipart_upload(
    const LiNaS3Client* client,
    const char* bucket,
    const char* key,
    const char* data,
    size_t data_len,
    size_t part_size
) {
    LiNaResult init_res = lina_s3_initiate_multipart(client, bucket, key);
    if (!init_res.status) return init_res;
    char* upload_id = init_res.payload.data;

    size_t count = (data_len == 0) ? 1 : (data_len + part_size - 1) / part_size;
    uint32_t* nums = (uint32_t*)calloc(count, sizeof(uint32_t));
    char** etags = (char**)calloc(count, sizeof(char*));

    for (size_t i = 0; i < count; ++i) {
        size_t off = i * part_size;
        size_t chunk = (data_len > off) ? (data_len - off) : 0;
        if (chunk > part_size) chunk = part_size;
        nums[i] = (uint32_t)(i + 1);
        LiNaResult pr = lina_s3_upload_part(client, bucket, key, upload_id, nums[i], data + off, chunk);
        if (!pr.status) {
            lina_s3_abort_multipart(client, bucket, key, upload_id);
            for (size_t j = 0; j < i; ++j) free(etags[j]);
            free(etags);
            free(nums);
            free(upload_id);
            return pr;
        }
        etags[i] = pr.payload.data;
    }

    LiNaResult comp = lina_s3_complete_multipart(
        client, bucket, key, upload_id, nums, (const char**)etags, count
    );
    if (!comp.status) {
        lina_s3_abort_multipart(client, bucket, key, upload_id);
    }
    for (size_t i = 0; i < count; ++i) free(etags[i]);
    free(etags);
    free(nums);
    free(upload_id);
    return comp;
}
