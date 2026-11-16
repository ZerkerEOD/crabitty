;; A component that imports `wasi:sockets` (plugins spec 6.2, 14.4): the host
;; does not link sockets, so this must fail to instantiate.
(component
  (import "wasi:sockets/tcp-create-socket@0.2.0" (instance
    (export "create-tcp-socket" (func (param "family" u8) (result u32)))
  ))
)
