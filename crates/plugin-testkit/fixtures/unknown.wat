;; A component importing an interface the host never provides.
(component
  (import "example:other/thing@1.0.0" (instance
    (export "go" (func))
  ))
)
