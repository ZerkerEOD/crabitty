module example.com/hello-plugin

go 1.27.1

require github.com/ZerkerEOD/crabitty/sdk/go v0.0.0

require go.bytecodealliance.org/pkg v0.4.1 // indirect

// Inside this repository. A plugin elsewhere drops this line and requires
// a published version of the SDK instead (nothing is published yet).
replace github.com/ZerkerEOD/crabitty/sdk/go => ../..
