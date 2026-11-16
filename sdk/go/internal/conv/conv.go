// Package conv converts between the generated bindings' types and the
// SDK's idiomatic ones.
package conv

import (
	witTypes "go.bytecodealliance.org/pkg/wit/types"

	"github.com/ZerkerEOD/hermitty/sdk/go/host/types"
	wt "github.com/ZerkerEOD/hermitty/sdk/go/internal/bindings/imports/hermitty_plugin_types"
)

// Err converts the WIT error.
func Err(e wt.Error) error {
	k := types.ErrorKind(e.Tag())
	out := &types.Error{Kind: k}
	switch e.Tag() {
	case wt.Error_Denied:
		out.Message = e.Denied()
	case wt.Error_Invalid:
		out.Message = e.Invalid()
	case wt.Error_Unsupported:
		out.Message = e.Unsupported()
	case wt.Error_Other:
		out.Message = e.Other()
	}
	return out
}

// Result unwraps a host result.
func Result[T any](r witTypes.Result[T, wt.Error]) (T, error) {
	if r.IsErr() {
		var zero T
		return zero, Err(r.Err())
	}
	return r.Ok(), nil
}

// Unit unwraps a host result without a value.
func Unit(r witTypes.Result[witTypes.Unit, wt.Error]) error {
	if r.IsErr() {
		return Err(r.Err())
	}
	return nil
}

// Opt converts a pointer to an option.
func Opt[T any](p *T) witTypes.Option[T] {
	if p == nil {
		return witTypes.None[T]()
	}
	return witTypes.Some(*p)
}

// Ptr converts an option to a pointer.
func Ptr[T any](o witTypes.Option[T]) *T {
	if o.IsNone() {
		return nil
	}
	v := o.Some()
	return &v
}

// OptStr is Opt for strings where "" means none.
func OptStr(s string) witTypes.Option[string] {
	if s == "" {
		return witTypes.None[string]()
	}
	return witTypes.Some(s)
}

// KVs converts key-value pairs to the WIT type.
func KVs(in []types.KeyValue) []wt.KeyValue {
	out := make([]wt.KeyValue, len(in))
	for i, kv := range in {
		out[i] = wt.KeyValue{Key: kv.Key, Value: kv.Value}
	}
	return out
}

// FromKVs converts key-value pairs from the WIT type.
func FromKVs(in []wt.KeyValue) []types.KeyValue {
	out := make([]types.KeyValue, len(in))
	for i, kv := range in {
		out[i] = types.KeyValue{Key: kv.Key, Value: kv.Value}
	}
	return out
}
