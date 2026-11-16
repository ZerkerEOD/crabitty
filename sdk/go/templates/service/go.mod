module example.com/hello-service

go 1.27.1

require github.com/ZerkerEOD/hermitty/sdk/go v0.0.0

// Inside this repository; a third-party plugin requires a released SDK
// version instead (nothing is published yet).
replace github.com/ZerkerEOD/hermitty/sdk/go => ../..
