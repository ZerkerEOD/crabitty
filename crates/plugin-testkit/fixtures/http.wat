;; A component that imports `wasi:http` (plugins spec 6.2, 14.4): not linked.
(component
  (import "wasi:http/outgoing-handler@0.2.0" (instance
    (export "handle" (func (param "request" u32) (result u32)))
  ))
)
