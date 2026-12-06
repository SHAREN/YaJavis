package main

import (
	"bytes"
	"encoding/binary"
	"net"
	"strings"
	"testing"
	"time"
)

func cb(obj, typ, phrase string, method uint64) []byte {
	p := append(num(1, method), blob(2, []byte(typ))...)
	p = append(p, blob(3, []byte(phrase))...)
	return envelope(append(blob(7, []byte(obj)), blob(15, p)...))
}
func TestActivation(t *testing.T) {
	for _, x := range []struct{ typ, phrase, w string }{{"activation", "^ Алиса", "alisa"}, {"activation/yandex", "Яндекс", "yandex"}, {"activation/alisa", "alisa", "alisa"}} {
		w, ok := activationEvent(cb(capability, x.typ, x.phrase, 2))
		if !ok || w != x.w {
			t.Fatalf("unexpected result %s %t", w, ok)
		}
	}
	for _, b := range [][]byte{cb("CommandSpotterCapability", "activation", "Алиса", 2), cb(capability, "command", "Алиса", 2), cb(capability, "activation/yandex", "Алиса", 2), cb(capability, "activation", "private speech", 2), cb(capability, "activation", "Алиса", 1), {255}} {
		if _, ok := activationEvent(b); ok {
			t.Fatal("accepted irrelevant event")
		}
	}
}
func TestSubscriptionOnly(t *testing.T) {
	b := subscription()
	if int(binary.LittleEndian.Uint32(b)) != len(b)-4 {
		t.Fatal("length")
	}
	f, _ := readFields(b[4:])
	v, _ := one(f, 252, 2)
	r, _ := readFields(v.data)
	if len(r) != 2 {
		t.Fatal("unexpected method")
	}
	a, _ := one(r, 7, 2)
	s, _ := one(r, 20, 2)
	sf, _ := readFields(s.data)
	id, _ := one(sf, 1, 2)
	if string(a.data) != capability || string(id.data) != capability || len(sf) != 1 {
		t.Fatal("incorrect subscription")
	}
}
func TestObserve(t *testing.T) {
	a, b := net.Pipe()
	defer a.Close()
	defer b.Close()
	done := make(chan error, 1)
	go func() {
		defer b.Close()
		got, err := readFrame(b)
		if err != nil {
			done <- err
			return
		}
		if !bytes.Equal(got, subscription()[4:]) {
			t.Error("wrong request")
		}
		bad := framed(cb(capability, "activation", "private speech", 2))
		if _, err = b.Write(bad); err != nil {
			done <- err
			return
		}
		good := framed(cb(capability, "activation/alisa", "Алиса", 2))
		_, err = b.Write(good)
		done <- err
	}()
	var out bytes.Buffer
	if err := observe(a, time.Second, &out); err != nil {
		t.Fatal(err)
	}
	if err := <-done; err != nil {
		t.Fatal(err)
	}
	s := out.String()
	if !strings.Contains(s, "event=ON_PHRASE_SPOTTED word=alisa") || !strings.Contains(s, "callbacks=1") || strings.Contains(s, "private speech") {
		t.Fatal(s)
	}
}
func TestOversize(t *testing.T) {
	h := make([]byte, 4)
	binary.LittleEndian.PutUint32(h, maxFrame+1)
	if _, err := readFrame(bytes.NewReader(h)); err == nil {
		t.Fatal("oversize accepted")
	}
}
