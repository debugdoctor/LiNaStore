#include "linaclient.h"

#include <algorithm>
#include <ctime>
#include <iomanip>
#include <openssl/hmac.h>
#include <openssl/sha.h>
#include <sstream>

namespace {

std::string sha256_hex(const std::string& input) {
    uint8_t digest[SHA256_DIGEST_LENGTH];
    SHA256(reinterpret_cast<const uint8_t*>(input.data()), input.size(), digest);
    std::ostringstream oss;
    oss << std::hex << std::setfill('0');
    for (int i = 0; i < SHA256_DIGEST_LENGTH; ++i) {
        oss << std::setw(2) << static_cast<unsigned>(digest[i]);
    }
    return oss.str();
}

std::vector<uint8_t> hmac_sha256(const std::vector<uint8_t>& key, const std::string& data) {
    std::vector<uint8_t> out(32);
    unsigned int out_len = 32;
    HMAC(
        EVP_sha256(),
        key.data(),
        static_cast<int>(key.size()),
        reinterpret_cast<const uint8_t*>(data.data()),
        data.size(),
        out.data(),
        &out_len
    );
    out.resize(out_len);
    return out;
}

std::string to_hex(const std::vector<uint8_t>& bytes) {
    std::ostringstream oss;
    oss << std::hex << std::setfill('0');
    for (uint8_t b : bytes) {
        oss << std::setw(2) << static_cast<unsigned>(b);
    }
    return oss.str();
}

std::vector<uint8_t> derive_signing_key(
    const std::string& secret,
    const std::string& date_stamp,
    const std::string& region
) {
    std::string k0 = "AWS4" + secret;
    auto k_date = hmac_sha256(std::vector<uint8_t>(k0.begin(), k0.end()), date_stamp);
    auto k_region = hmac_sha256(k_date, region);
    auto k_service = hmac_sha256(k_region, "s3");
    return hmac_sha256(k_service, "aws4_request");
}

std::string aws_uri_encode(const std::string& input, bool encode_slash) {
    std::ostringstream out;
    for (unsigned char c : input) {
        if ((c >= 'A' && c <= 'Z') || (c >= 'a' && c <= 'z') || (c >= '0' && c <= '9')
            || c == '-' || c == '_' || c == '.' || c == '~') {
            out << static_cast<char>(c);
        } else if (c == '/' && !encode_slash) {
            out << '/';
        } else {
            out << '%' << std::uppercase << std::hex << std::setw(2) << std::setfill('0')
                << static_cast<unsigned>(c) << std::nouppercase << std::dec;
        }
    }
    return out.str();
}

std::string normalize_path(const std::string& bucket, const std::string& key) {
    size_t pos = 0;
    while (pos < key.size() && key[pos] == '/') ++pos;
    return "/" + bucket + "/" + key.substr(pos);
}

std::string canonical_query(const std::string& query) {
    if (query.empty()) return "";
    std::vector<std::pair<std::string, std::string>> pairs;
    std::istringstream iss(query);
    std::string item;
    while (std::getline(iss, item, '&')) {
        if (item.empty()) continue;
        size_t eq = item.find('=');
        if (eq == std::string::npos) {
            pairs.emplace_back(item, "");
        } else {
            pairs.emplace_back(item.substr(0, eq), item.substr(eq + 1));
        }
    }
    std::sort(pairs.begin(), pairs.end());
    std::string out;
    for (size_t i = 0; i < pairs.size(); ++i) {
        if (i > 0) out += '&';
        out += aws_uri_encode(pairs[i].first, true) + "=" + aws_uri_encode(pairs[i].second, true);
    }
    return out;
}

std::string extract_xml_tag(const std::string& xml, const std::string& tag) {
    std::string open = "<" + tag + ">";
    std::string close = "</" + tag + ">";
    size_t s = xml.find(open);
    if (s == std::string::npos) return "";
    s += open.size();
    size_t e = xml.find(close, s);
    if (e == std::string::npos) return "";
    return xml.substr(s, e - s);
}

struct HttpResp {
    int status = 0;
    std::string etag;
    std::vector<char> body;
};

HttpResp http_send(
    const std::string& host,
    int port,
    const std::string& method,
    const std::string& path,
    const std::string& query,
    const std::vector<char>& body,
    const std::string& content_type,
    const std::string& access_key,
    const std::string& secret_key,
    const std::string& region
) {
    struct addrinfo hints{}, *res = nullptr;
    hints.ai_family = AF_INET;
    hints.ai_socktype = SOCK_STREAM;
    std::string port_str = std::to_string(port);
    if (getaddrinfo(host.c_str(), port_str.c_str(), &hints, &res) != 0 || !res) {
        throw LiNaClientException("Failed to resolve S3 host: " + host);
    }

    SOCKET s = socket(res->ai_family, res->ai_socktype, res->ai_protocol);
    if (s == INVALID_SOCKET || connect(s, res->ai_addr, res->ai_addrlen) != 0) {
        if (s != INVALID_SOCKET) close(s);
        freeaddrinfo(res);
        throw LiNaClientException("Failed to connect to S3 server");
    }
    freeaddrinfo(res);

    std::ostringstream req;
    std::string host_hdr = host + ":" + port_str;
    req << method << " " << path << (query.empty() ? "" : "?" + query) << " HTTP/1.1\r\n"
        << "Host: " << host_hdr << "\r\n"
        << "Content-Length: " << body.size() << "\r\n"
        << "Connection: close\r\n";
    if (!content_type.empty()) {
        req << "Content-Type: " << content_type << "\r\n";
    }

    if (!access_key.empty() && !secret_key.empty()) {
        std::time_t now_t = std::time(nullptr);
        std::tm tm_utc{};
        gmtime_r(&now_t, &tm_utc);
        char date_stamp[16], amz_date[32];
        std::strftime(date_stamp, sizeof(date_stamp), "%Y%m%d", &tm_utc);
        std::strftime(amz_date, sizeof(amz_date), "%Y%m%dT%H%M%SZ", &tm_utc);

        std::string scope = std::string(date_stamp) + "/" + region + "/s3/aws4_request";
        std::string canon_req = method + "\n"
            + aws_uri_encode(path, false) + "\n"
            + canonical_query(query) + "\n"
            + "host:" + host_hdr + "\n"
            + "x-amz-content-sha256:UNSIGNED-PAYLOAD\n"
            + "x-amz-date:" + amz_date + "\n\n"
            + "host;x-amz-content-sha256;x-amz-date\n"
            + "UNSIGNED-PAYLOAD";
        std::string sts = std::string("AWS4-HMAC-SHA256\n") + amz_date + "\n" + scope + "\n" + sha256_hex(canon_req);
        auto sk = derive_signing_key(secret_key, date_stamp, region);
        std::string sig = to_hex(hmac_sha256(sk, sts));

        req << "x-amz-date: " << amz_date << "\r\n"
            << "x-amz-content-sha256: UNSIGNED-PAYLOAD\r\n"
            << "Authorization: AWS4-HMAC-SHA256 Credential=" << access_key << "/" << scope
            << ", SignedHeaders=host;x-amz-content-sha256;x-amz-date, Signature=" << sig << "\r\n";
    }
    req << "\r\n";

    std::string hdr = req.str();
    size_t sent = 0;
    while (sent < hdr.size()) {
        ssize_t n = send(s, hdr.data() + sent, hdr.size() - sent, 0);
        if (n <= 0) { close(s); throw LiNaClientException("Failed to send HTTP header"); }
        sent += static_cast<size_t>(n);
    }
    sent = 0;
    while (sent < body.size()) {
        ssize_t n = send(s, body.data() + sent, body.size() - sent, 0);
        if (n <= 0) { close(s); throw LiNaClientException("Failed to send HTTP body"); }
        sent += static_cast<size_t>(n);
    }

    std::string raw;
    char buf[4096];
    for (;;) {
        ssize_t n = recv(s, buf, sizeof(buf), 0);
        if (n <= 0) break;
        raw.append(buf, static_cast<size_t>(n));
    }
    close(s);

    size_t hdr_end = raw.find("\r\n\r\n");
    if (hdr_end == std::string::npos) {
        throw LiNaClientException("Malformed HTTP response from S3 server");
    }

    HttpResp resp;
    std::string head = raw.substr(0, hdr_end);
    size_t sp1 = head.find(' ');
    if (sp1 != std::string::npos) {
        resp.status = std::atoi(head.c_str() + sp1 + 1);
    }

    std::istringstream hss(head);
    std::string line;
    while (std::getline(hss, line)) {
        if (!line.empty() && line.back() == '\r') line.pop_back();
        if (line.size() >= 5 && strncasecmp(line.c_str(), "etag:", 5) == 0) {
            size_t p = 5;
            while (p < line.size() && (line[p] == ' ' || line[p] == '\t')) ++p;
            resp.etag = line.substr(p);
        }
    }

    std::string b = raw.substr(hdr_end + 4);
    resp.body.assign(b.begin(), b.end());
    return resp;
}

} // namespace

LiNaS3Client::LiNaS3Client(
    std::string host,
    int port,
    std::string access_key,
    std::string secret_key,
    std::string region
) : host(std::move(host)),
    port(port),
    access_key(std::move(access_key)),
    secret_key(std::move(secret_key)),
    region(region.empty() ? "us-east-1" : std::move(region)) {}

std::string LiNaS3Client::presignUrl(
    const std::string& method,
    const std::string& bucket,
    const std::string& key,
    uint64_t expires_secs
) const {
    if (access_key.empty() || secret_key.empty()) {
        throw LiNaClientException("access_key and secret_key are required to presign URLs");
    }
    std::time_t now_t = std::time(nullptr);
    std::tm tm_utc{};
    gmtime_r(&now_t, &tm_utc);
    char date_stamp[16], amz_date[32];
    std::strftime(date_stamp, sizeof(date_stamp), "%Y%m%d", &tm_utc);
    std::strftime(amz_date, sizeof(amz_date), "%Y%m%dT%H%M%SZ", &tm_utc);

    std::string scope = std::string(date_stamp) + "/" + region + "/s3/aws4_request";
    std::string cred = access_key + "/" + scope;
    std::string host_hdr = host + ":" + std::to_string(port);
    std::string path = normalize_path(bucket, key);

    std::string canon_q = "X-Amz-Algorithm=AWS4-HMAC-SHA256"
        "&X-Amz-Credential=" + aws_uri_encode(cred, true)
        + "&X-Amz-Date=" + amz_date
        + "&X-Amz-Expires=" + std::to_string(expires_secs)
        + "&X-Amz-SignedHeaders=host";

    std::string canon_req = method + "\n"
        + aws_uri_encode(path, false) + "\n"
        + canon_q + "\n"
        + "host:" + host_hdr + "\n\n"
        + "host\n"
        + "UNSIGNED-PAYLOAD";

    std::string sts = std::string("AWS4-HMAC-SHA256\n") + amz_date + "\n" + scope + "\n" + sha256_hex(canon_req);
    auto sk = derive_signing_key(secret_key, date_stamp, region);
    std::string sig = to_hex(hmac_sha256(sk, sts));

    return "http://" + host_hdr + path + "?" + canon_q + "&X-Amz-Signature=" + sig;
}

std::string LiNaS3Client::putObject(const std::string& bucket, const std::string& key, const std::vector<char>& data) const {
    auto r = http_send(host, port, "PUT", normalize_path(bucket, key), "", data, "", access_key, secret_key, region);
    if (r.status < 200 || r.status >= 300) {
        throw LiNaClientException("S3 PUT failed with HTTP " + std::to_string(r.status));
    }
    return r.etag;
}

std::vector<char> LiNaS3Client::getObject(const std::string& bucket, const std::string& key) const {
    auto r = http_send(host, port, "GET", normalize_path(bucket, key), "", {}, "", access_key, secret_key, region);
    if (r.status < 200 || r.status >= 300) {
        throw LiNaClientException("S3 GET failed with HTTP " + std::to_string(r.status));
    }
    return r.body;
}

void LiNaS3Client::deleteObject(const std::string& bucket, const std::string& key) const {
    auto r = http_send(host, port, "DELETE", normalize_path(bucket, key), "", {}, "", access_key, secret_key, region);
    if (r.status < 200 || r.status >= 300) {
        throw LiNaClientException("S3 DELETE failed with HTTP " + std::to_string(r.status));
    }
}

std::string LiNaS3Client::initiateMultipartUpload(const std::string& bucket, const std::string& key) const {
    auto r = http_send(host, port, "POST", normalize_path(bucket, key), "uploads", {}, "", access_key, secret_key, region);
    if (r.status != 200) {
        throw LiNaClientException("S3 InitiateMultipart failed with HTTP " + std::to_string(r.status));
    }
    std::string xml(r.body.begin(), r.body.end());
    std::string uid = extract_xml_tag(xml, "UploadId");
    if (uid.empty()) throw LiNaClientException("Missing UploadId in response");
    return uid;
}

std::string LiNaS3Client::uploadPart(
    const std::string& bucket,
    const std::string& key,
    const std::string& upload_id,
    uint32_t part_number,
    const std::vector<char>& data
) const {
    std::string query = "partNumber=" + std::to_string(part_number) + "&uploadId=" + aws_uri_encode(upload_id, true);
    auto r = http_send(host, port, "PUT", normalize_path(bucket, key), query, data, "", access_key, secret_key, region);
    if (r.status != 200) {
        throw LiNaClientException("S3 UploadPart failed with HTTP " + std::to_string(r.status));
    }
    return r.etag;
}

std::string LiNaS3Client::completeMultipartUpload(
    const std::string& bucket,
    const std::string& key,
    const std::string& upload_id,
    const std::vector<std::pair<uint32_t, std::string>>& parts
) const {
    std::ostringstream oss;
    oss << "<CompleteMultipartUpload>";
    for (const auto& p : parts) {
        oss << "<Part><PartNumber>" << p.first << "</PartNumber><ETag>" << p.second << "</ETag></Part>";
    }
    oss << "</CompleteMultipartUpload>";
    std::string body_str = oss.str();
    std::vector<char> body(body_str.begin(), body_str.end());

    std::string query = "uploadId=" + aws_uri_encode(upload_id, true);
    auto r = http_send(host, port, "POST", normalize_path(bucket, key), query, body, "application/xml", access_key, secret_key, region);
    if (r.status != 200) {
        throw LiNaClientException("S3 CompleteMultipart failed with HTTP " + std::to_string(r.status));
    }
    std::string xml(r.body.begin(), r.body.end());
    return extract_xml_tag(xml, "ETag");
}

void LiNaS3Client::abortMultipartUpload(
    const std::string& bucket,
    const std::string& key,
    const std::string& upload_id
) const {
    std::string query = "uploadId=" + aws_uri_encode(upload_id, true);
    auto r = http_send(host, port, "DELETE", normalize_path(bucket, key), query, {}, "", access_key, secret_key, region);
    if (r.status != 200 && r.status != 204) {
        throw LiNaClientException("S3 AbortMultipart failed with HTTP " + std::to_string(r.status));
    }
}

std::string LiNaS3Client::uploadMultipart(
    const std::string& bucket,
    const std::string& key,
    const std::vector<char>& data,
    size_t part_size
) const {
    if (part_size == 0) throw LiNaClientException("part_size must be positive");
    std::string upload_id = initiateMultipartUpload(bucket, key);
    std::vector<std::pair<uint32_t, std::string>> uploaded;
    try {
        size_t offset = 0;
        uint32_t part_num = 1;
        do {
            size_t len = std::min(part_size, data.size() - offset);
            std::vector<char> chunk(data.begin() + offset, data.begin() + offset + len);
            std::string etag = uploadPart(bucket, key, upload_id, part_num, chunk);
            uploaded.emplace_back(part_num, std::move(etag));
            offset += len;
            part_num++;
        } while (offset < data.size());
        return completeMultipartUpload(bucket, key, upload_id, uploaded);
    } catch (...) {
        try {
            abortMultipartUpload(bucket, key, upload_id);
        } catch (...) {
        }
        throw;
    }
}
