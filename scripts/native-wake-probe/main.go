// Experimental subscription observer, not an activation implementation.
// Only the local add-listener request is sent. No audio, raw payloads or
// arbitrary text is logged, and no Alice or Jarvis session is started.
package main

import (
	"encoding/binary"
	"flag"
	"fmt"
	"io"
	"net"
	"os"
	"strings"
	"time"
)

const capability = "ActivationSpotterCapability"
const address = "127.0.0.1:9875"
const maxFrame = 512 * 1024

type field struct {
	n, wire, value uint64
	data           []byte
}

func readFields(b []byte) ([]field, bool) {
	var fs []field
	for len(b) > 0 {
		if len(fs) >= 1024 {
			return nil, false
		}
		k, n := binary.Uvarint(b)
		if n <= 0 || k>>3 == 0 {
			return nil, false
		}
		b = b[n:]
		f := field{n: k >> 3, wire: k & 7}
		switch f.wire {
		case 0:
			v, m := binary.Uvarint(b)
			if m <= 0 {
				return nil, false
			}
			f.value = v
			b = b[m:]
		case 1:
			if len(b) < 8 {
				return nil, false
			}
			b = b[8:]
		case 2:
			v, m := binary.Uvarint(b)
			if m <= 0 || v > uint64(len(b)-m) {
				return nil, false
			}
			b = b[m:]
			f.data = b[:int(v)]
			b = b[int(v):]
		case 5:
			if len(b) < 4 {
				return nil, false
			}
			b = b[4:]
		default:
			return nil, false
		}
		fs = append(fs, f)
	}
	return fs, true
}
func one(fs []field, n, w uint64) (field, bool) {
	var found field
	count := 0
	for _, f := range fs {
		if f.n == n {
			count++
			found = f
		}
	}
	return found, count == 1 && found.wire == w
}
func num(n, v uint64) []byte { return binary.AppendUvarint(binary.AppendUvarint(nil, n<<3), v) }
func blob(n uint64, b []byte) []byte {
	a := binary.AppendUvarint(nil, n<<3|2)
	a = binary.AppendUvarint(a, uint64(len(b)))
	return append(a, b...)
}
func envelope(remote []byte) []byte {
	return append(blob(252, remote), num(253, 210)...)
}
func framed(b []byte) []byte {
	h := make([]byte, 4)
	binary.LittleEndian.PutUint32(h, uint32(len(b)))
	return append(h, b...)
}
func subscription() []byte {
	sub := blob(1, []byte(capability))
	remote := append(blob(7, []byte(capability)), blob(20, sub)...)
	return framed(envelope(remote))
}
func word(s string) string {
	switch strings.ToLower(strings.TrimSpace(strings.TrimPrefix(strings.TrimSpace(s), "^"))) {
	case "alisa", "алиса":
		return "alisa"
	case "yandex", "яндекс":
		return "yandex"
	default:
		return ""
	}
}
func activationEvent(b []byte) (string, bool) {
	e, ok := readFields(b)
	if !ok {
		return "", false
	}
	tag, ok := one(e, 253, 0)
	if !ok || tag.value != 210 {
		return "", false
	}
	r, ok := one(e, 252, 2)
	if !ok {
		return "", false
	}
	fs, ok := readFields(r.data)
	if !ok {
		return "", false
	}
	obj, ok := one(fs, 7, 2)
	if !ok || string(obj.data) != capability {
		return "", false
	}
	cb, ok := one(fs, 15, 2)
	if !ok {
		return "", false
	}
	c, ok := readFields(cb.data)
	if !ok {
		return "", false
	}
	method, ok := one(c, 1, 0)
	if !ok || method.value != 2 {
		return "", false
	}
	p, ok := one(c, 3, 2)
	if !ok {
		return "", false
	}
	w := word(string(p.data))
	if w == "" {
		return "", false
	}
	valid := false
	for _, f := range c {
		if f.n != 2 || f.wire != 2 {
			continue
		}
		t := string(f.data)
		if strings.HasPrefix(t, "activation/") && t != "activation/"+w {
			return "", false
		}
		if t == "activation" || t == "activation/"+w {
			valid = true
		}
	}
	return w, valid
}
func readFrame(r io.Reader) ([]byte, error) {
	var h [4]byte
	if _, err := io.ReadFull(r, h[:]); err != nil {
		return nil, err
	}
	n := binary.LittleEndian.Uint32(h[:])
	if n == 0 || n > maxFrame {
		return nil, fmt.Errorf("invalid frame length")
	}
	b := make([]byte, int(n))
	_, err := io.ReadFull(r, b)
	return b, err
}
func observe(c net.Conn, d time.Duration, out io.Writer) error {
	if err := c.SetDeadline(time.Now().Add(d)); err != nil {
		return err
	}
	req := subscription()
	n, err := c.Write(req)
	if err != nil {
		return err
	}
	if n != len(req) {
		return io.ErrShortWrite
	}
	fmt.Fprintln(out, "event=subscription_sent capability=activation")
	count := 0
	for i := 0; i < 4096; i++ {
		b, err := readFrame(c)
		if err != nil {
			if ne, ok := err.(net.Error); ok && ne.Timeout() {
				fmt.Fprintf(out, "event=finished callbacks=%d\n", count)
				return nil
			}
			if err == io.EOF {
				fmt.Fprintf(out, "event=disconnected callbacks=%d\n", count)
				return nil
			}
			return err
		}
		if w, ok := activationEvent(b); ok {
			count++
			fmt.Fprintf(out, "utc=%s event=ON_PHRASE_SPOTTED word=%s\n", time.Now().UTC().Format(time.RFC3339Nano), w)
		}
	}
	fmt.Fprintf(out, "event=frame_limit callbacks=%d\n", count)
	return nil
}
func main() {
	seconds := flag.Int("seconds", 60, "observation duration in seconds (1–300)")
	flag.Parse()
	if *seconds < 1 || *seconds > 300 {
		fmt.Fprintln(os.Stderr, "invalid duration")
		os.Exit(2)
	}
	c, err := net.DialTimeout("tcp", address, 2*time.Second)
	if err != nil {
		fmt.Fprintln(os.Stderr, "event=connection_failed")
		os.Exit(1)
	}
	defer c.Close()
	if err := observe(c, time.Duration(*seconds)*time.Second, os.Stdout); err != nil {
		fmt.Fprintln(os.Stderr, "event=observation_failed")
		os.Exit(1)
	}
}
