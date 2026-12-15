// Package wanbody prepares optional New API -> Shim JSON request bodies.
// Call after selecting the trusted channel and serializing the final upstream JSON,
// before building or signing the outbound HTTP request. Never pass client headers.
package wanbody

import (
	"bytes"
	"crypto/sha256"
	"encoding/hex"
	"mime"
	"net/http"
	"net/url"
	"strings"

	"github.com/klauspost/compress/zstd"
)

const DigestHeader = "X-Tokmo-Body-Sha256"
const MaxBytes = 8 << 20
const MinBytes = 32 << 10

// Pool bounds concurrent work. A busy encoder never builds a second request queue.
type Pool struct{ available chan *zstd.Encoder }

func New() (*Pool, error) {
	p := &Pool{make(chan *zstd.Encoder, 2)}
	for i := 0; i < cap(p.available); i++ {
		enc, err := zstd.NewWriter(nil, zstd.WithEncoderLevel(zstd.SpeedFastest),
			zstd.WithEncoderConcurrency(1), zstd.WithSingleSegment(true), zstd.WithEncoderCRC(true))
		if err != nil {
			return nil, err
		}
		p.available <- enc
	}
	return p, nil
}

// Prepare returns a reader for http.NewRequestWithContext, sanitized header copies
// and whether compression was used. enabled comes from a server-side rollout rule.
// Do not use for streaming uploads, previously signed bodies or external destinations.
func (p *Pool) Prepare(enabled bool, dest *url.URL, method string, headers http.Header, raw []byte) (*bytes.Reader, http.Header, bool) {
	h := headers.Clone()
	if h == nil {
		h = make(http.Header)
	}
	skip := false
	for k := range h {
		switch strings.ToLower(k) {
		case "x-tokmo-body-sha256", "content-length":
			delete(h, k)
		case "content-encoding", "transfer-encoding", "content-md5", "content-digest", "digest", "content-range", "trailer", "signature", "signature-input":
			skip = true
		}
	}
	plain := func() (*bytes.Reader, http.Header, bool) { return bytes.NewReader(raw), h, false }
	if !enabled || p == nil || skip || method != http.MethodPost || dest == nil || dest.Scheme != "http" ||
		dest.Host != "10.98.0.1:8080" || dest.User != nil || dest.Opaque != "" || dest.RawPath != "" ||
		len(raw) < MinBytes || len(raw) > MaxBytes {
		return plain()
	}
	switch dest.Path {
	case "/v1/chat/completions", "/v1/responses", "/v1/messages", "/v1/messages/count_tokens", "/beta/chat/completions":
	default:
		return plain()
	}
	typ, _, err := mime.ParseMediaType(h.Get("Content-Type"))
	if err != nil || typ != "application/json" || len(h.Values("Content-Type")) != 1 {
		return plain()
	}
	var enc *zstd.Encoder
	select {
	case enc = <-p.available:
	default:
		return plain()
	}
	defer func() { p.available <- enc }()
	data := enc.EncodeAll(raw, nil)
	if len(data)*10 > len(raw)*9 || len(data)*64 < len(raw) {
		return plain()
	}
	sum := sha256.Sum256(raw)
	h.Set("Content-Encoding", "zstd")
	h.Set(DigestHeader, hex.EncodeToString(sum[:]))
	return bytes.NewReader(data), h, true
}
