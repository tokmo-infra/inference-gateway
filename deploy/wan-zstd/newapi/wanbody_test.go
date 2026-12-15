package wanbody

import (
	"bytes"
	"crypto/sha256"
	"encoding/hex"
	"fmt"
	"io"
	"math/rand"
	"net/http"
	"net/url"
	"os"
	"path/filepath"
	"strings"
	"sync"
	"testing"

	"github.com/klauspost/compress/zstd"
)

func sample(model string) []byte {
	var b strings.Builder
	rng := rand.New(rand.NewSource(1214))
	for i := 0; i < 8000; i++ {
		fmt.Fprintf(&b, "line %d: independent fixture %016x, ", i, rng.Uint64())
	}
	return []byte(fmt.Sprintf(`{"model":"%s","messages":[{"role":"user","content":"%s"}],"stream":true}`, model, b.String()))
}

func TestAnyModel(t *testing.T) {
	p, err := New()
	if err != nil {
		t.Fatal(err)
	}
	decoder, err := zstd.NewReader(nil)
	if err != nil {
		t.Fatal(err)
	}
	defer decoder.Close()
	for _, m := range []string{"deepseek-v4.1-flash-1214", "deepseek-v4.1-flash-1017", "kimi-k3.1-pro", "future"} {
		raw := sample(m)
		for _, api := range []string{"chat/completions", "responses", "messages", "messages/count_tokens"} {
			u, _ := url.Parse("http://10.98.0.1:8080/v1/" + api)
			headers := http.Header{"Content-Type": {"application/json; charset=utf-8"}, "Content-Length": {"99"}, "X-Session-Id": {"s1"}, "X-Tokmo-Body-Sha256": {"untrusted"}}
			reader, h, ok := p.Prepare(true, u, "POST", headers, raw)
			req, err := http.NewRequest("POST", u.String(), reader)
			if err != nil {
				t.Fatal(err)
			}
			wire, err := io.ReadAll(req.Body)
			if err != nil {
				t.Fatal(err)
			}
			req.Body.Close()
			digest := sha256.Sum256(raw)
			if !ok || h.Get("Content-Encoding") != "zstd" || h.Get(DigestHeader) != hex.EncodeToString(digest[:]) || h.Get("X-Session-Id") != "s1" || req.ContentLength != int64(len(wire)) || headers.Get(DigestHeader) != "untrusted" || h.Get("Content-Length") != "" {
				t.Fatalf("%s %s on=%v len=%d wire=%d original=%d session=%v hashOK=%v originalHeader=%v", m, api, ok, req.ContentLength, len(wire), len(raw), h.Get("X-Session-Id"), h.Get(DigestHeader) == hex.EncodeToString(digest[:]), headers.Get(DigestHeader))
			}
			if dir := os.Getenv("WAN_FIXTURE_DIR"); dir != "" && api == "chat/completions" && m != "future" {
				for ext, content := range map[string][]byte{"zst": wire, "sha256": []byte(h.Get(DigestHeader)), "json": raw} {
					if err := os.WriteFile(filepath.Join(dir, m+"."+ext), content, 0600); err != nil {
						t.Fatal(err)
					}
				}
			}
			var frame zstd.Header
			if frame.Decode(wire) != nil || !frame.HasFCS || frame.FrameContentSize != uint64(len(raw)) {
				t.Fatal("missing frame size")
			}
			recovered, err := decoder.DecodeAll(wire, nil)
			if err != nil || !bytes.Equal(recovered, raw) {
				t.Fatal(m, api, err)
			}
		}
	}
}

func TestFallback(t *testing.T) {
	p, err := New()
	if err != nil {
		t.Fatal(err)
	}
	raw := sample("other")
	u, _ := url.Parse("http://10.98.0.1:8080/v1/chat/completions")
	other, _ := url.Parse("https://example.invalid/v1/chat/completions")
	random := make([]byte, MinBytes)
	rand.New(rand.NewSource(1)).Read(random)
	base := http.Header{"Content-Type": {"application/json"}, "x-tokmo-body-sha256": {"forged"}}
	for _, x := range []struct {
		enable bool
		dest   *url.URL
		body   []byte
		header string
	}{
		{false, u, raw, ""}, {true, other, raw, ""}, {true, u, raw, "Content-Encoding"}, {true, u, raw, "Transfer-Encoding"},
		{true, u, raw, "Content-Digest"}, {true, u, raw[:100], ""}, {true, u, make([]byte, MaxBytes+1), ""},
		{true, u, make([]byte, MinBytes), ""}, {true, u, random, ""},
	} {
		h := base.Clone()
		if x.header != "" {
			h.Set(x.header, "gzip")
		}
		r, h, ok := p.Prepare(x.enable, x.dest, "POST", h, x.body)
		data, _ := io.ReadAll(r)
		if ok || !bytes.Equal(data, x.body) || h["x-tokmo-body-sha256"] != nil {
			t.Fatal(x.header)
		}
	}
	var wg sync.WaitGroup
	for i := 0; i < 12; i++ {
		wg.Add(1)
		go func() { defer wg.Done(); p.Prepare(true, u, "POST", base, raw) }()
	}
	wg.Wait()
	if len(p.available) != cap(p.available) {
		t.Fatal("leaked encoder")
	}
}
