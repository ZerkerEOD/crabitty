//go:build !linux

package main

func probePtrace() string { return "unsupported" }
