package main

import (
	"bytes"
	"context"
	"encoding/base64"
	"encoding/json"
	"fmt"
	"io"
	"net/http"
	"net/http/httptest"
	"strings"
	"sync/atomic"
	"testing"
	"time"
)

func TestControllerMessages(t *testing.T) {
	input := strings.Join([]string{
		`{"action":"configure","endpoint":"127.0.0.1:51820"}`,
		`{"action":"benchmark","path":"wireguard","workload":"download","url":"https://example.com/","bytes":100}`,
		`{"action":"status"}`,
		`{"action":"close"}`,
	}, "\n")
	var output bytes.Buffer
	if err := run(context.Background(), strings.NewReader(input), &output, pacProxy, controlIdleTimeout); err != nil {
		t.Fatal(err)
	}
	decoder := json.NewDecoder(&output)
	var public string
	for _, want := range []string{"public_key", "error", "error", "status", "closed"} {
		var got map[string]any
		if err := decoder.Decode(&got); err != nil {
			t.Fatal(err)
		}
		if got["type"] != want {
			t.Errorf("message type = %q, want %q", got["type"], want)
		}
		if want == "public_key" {
			public, _ = got["public_key"].(string)
			key, err := base64.StdEncoding.DecodeString(public)
			if err != nil || len(key) != 32 {
				t.Fatal("public key must encode 32 bytes")
			}
		}
		if want == "status" && got["configured"] != false {
			t.Error("invalid endpoint configured")
		}
	}
	output.Reset()
	if err := run(context.Background(), strings.NewReader(""), &output, pacProxy, controlIdleTimeout); err != nil {
		t.Fatal(err)
	}
	if strings.Contains(output.String(), public) {
		t.Error("client public key reused across launches")
	}
}

func TestDownloadAndUpload(t *testing.T) {
	var downloads, uploads atomic.Int64
	content := bytes.Repeat([]byte("a"), 32)
	origin := httptest.NewTLSServer(http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
		switch r.Method {
		case http.MethodGet:
			if r.Header.Get("Range") != "bytes=0-31" {
				t.Error("download did not request exact range")
			}
			downloads.Add(1)
			w.Header().Set("Content-Range", "bytes 0-31/256")
			w.WriteHeader(http.StatusPartialContent)
			_, _ = w.Write(content)
		case http.MethodPost:
			got, err := io.Copy(io.Discard, r.Body)
			if err != nil || got != int64(len(content)) || r.ContentLength != got {
				t.Errorf("origin received %d bytes, err = %v", got, err)
			}
			uploads.Add(1)
			w.Header().Set("X-Bytes-Received", fmt.Sprint(got))
			w.WriteHeader(http.StatusNoContent)
		}
	}))
	defer origin.Close()
	for _, tc := range []struct {
		workload string
		streams  int
	}{
		{"download", 1}, {"parallel", 4}, {"upload", 1},
	} {
		t.Run(tc.workload, func(t *testing.T) {
			var output bytes.Buffer
			req := command{Path: "wireguard", Workload: tc.workload, URL: origin.URL, Bytes: int64(len(content))}
			if !validBenchmark(req) {
				t.Fatal("valid benchmark rejected")
			}
			benchmark(context.Background(), json.NewEncoder(&output), origin.Client(), req)
			decoder := json.NewDecoder(&output)
			var start map[string]any
			if err := decoder.Decode(&start); err != nil || start["type"] != "benchmark_start" {
				t.Fatalf("start = %v, err = %v", start, err)
			}
			var result struct {
				Type      string
				Success   int
				Bytes     int
				PerStream []streamResult `json:"per_stream"`
			}
			if err := decoder.Decode(&result); err != nil {
				t.Fatal(err)
			}
			if result.Type != "benchmark_result" || result.Success != tc.streams ||
				result.Bytes != tc.streams*len(content) || len(result.PerStream) != tc.streams {
				t.Errorf("unexpected benchmark result: %+v", result)
			}
		})
	}
	if downloads.Load() != 5 || uploads.Load() != 1 {
		t.Errorf("origin counted %d downloads and %d uploads", downloads.Load(), uploads.Load())
	}
}

func TestRejectedTransfersFail(t *testing.T) {
	for _, tc := range []struct {
		workload string
		status   int
		body     string
	}{
		{"download", http.StatusOK, ""},
		{"upload", http.StatusTooManyRequests, ""},
		{"upload", http.StatusOK, "size=31"},
	} {
		t.Run(tc.workload, func(t *testing.T) {
			origin := httptest.NewTLSServer(http.HandlerFunc(func(w http.ResponseWriter, _ *http.Request) {
				w.WriteHeader(tc.status)
				_, _ = io.WriteString(w, tc.body)
			}))
			defer origin.Close()
			got := runStream(context.Background(), origin.Client(), command{Workload: tc.workload, URL: origin.URL, Bytes: 32})
			if got.HTTPStatus != tc.status || got.Bytes != 0 || got.Error == "" {
				t.Errorf("failed transfer result: %+v", got)
			}
		})
	}
}

func TestActiveBenchmarkStopsOnControlCloseOrCancel(t *testing.T) {
	for _, tc := range []string{"stdin EOF", "canceled parent"} {
		t.Run(tc, func(t *testing.T) {
			requested := make(chan struct{})
			release := make(chan struct{})
			proxy := httptest.NewServer(http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
				if r.Method != http.MethodConnect {
					t.Error("expected CONNECT")
				}
				close(requested)
				<-release
			}))
			defer proxy.Close()
			defer close(release)
			ctx, cancel := context.WithCancel(context.Background())
			defer cancel()
			in, send := io.Pipe()
			defer in.Close()
			defer send.Close()
			receive, out := io.Pipe()
			defer receive.Close()
			defer out.Close()
			done := make(chan error, 1)
			go func() {
				done <- run(ctx, in, out, proxy.URL, controlIdleTimeout)
				out.Close()
			}()
			decoder := json.NewDecoder(receive)
			read := func(want string) map[string]any {
				t.Helper()
				reply := make(map[string]any)
				decoded := make(chan error, 1)
				go func() { decoded <- decoder.Decode(&reply) }()
				select {
				case err := <-decoded:
					if err != nil || reply["type"] != want {
						t.Fatalf("expected %s, got %q (err=%v)", want, reply["type"], err)
					}
				case <-time.After(2 * time.Second):
					t.Fatalf("timed out waiting for %s", want)
				}
				return reply
			}
			read("public_key")
			err := json.NewEncoder(send).Encode(command{
				Action: "benchmark", Path: "pac", Workload: "download",
				URL: "https://example.com/", Bytes: 32,
			})
			if err != nil {
				t.Fatal(err)
			}
			read("benchmark_start")
			select {
			case <-requested:
			case <-time.After(2 * time.Second):
				t.Fatal("benchmark never connected to fake proxy")
			}
			if tc == "stdin EOF" {
				send.Close()
			} else {
				cancel()
			}
			result := read("benchmark_result")
			if result["success"] != float64(0) || result["bytes"] != float64(0) {
				t.Error("canceled transfer reported success")
			}
			select {
			case err := <-done:
				if err != nil {
					t.Fatal(err)
				}
			case <-time.After(2 * time.Second):
				t.Fatal("tunnel controller remained active after cancellation")
			}
		})
	}
}

func TestControlIdleTimeoutWithOpenPipe(t *testing.T) {
	in, send := io.Pipe()
	defer in.Close()
	defer send.Close()
	done := make(chan error, 1)
	go func() {
		done <- run(context.Background(), in, io.Discard, pacProxy, 50*time.Millisecond)
	}()
	select {
	case err := <-done:
		if err != nil {
			t.Fatal(err)
		}
	case <-time.After(2 * time.Second):
		t.Fatal("benchmark client remained active with an idle open pipe")
	}
}
