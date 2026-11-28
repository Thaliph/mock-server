# gRPC reflection fixtures (#462)

Binary protobuf fixtures of the GRP-49 to GRP-55 tests. CI has no `protoc`: the `.binpb` files
are committed. They were made with libprotoc 36.1, in this directory.

## Reflection messages (GRP-49)

`reflection.proto` is a reduced copy of `grpc/reflection/v1/reflection.proto`, with the same
field numbers.

```sh
Q=grpc.reflection.v1.ServerReflectionRequest
R=grpc.reflection.v1.ServerReflectionResponse
echo 'list_services: ""' | protoc -I. --encode=$Q reflection.proto > list_services.binpb
echo 'file_containing_symbol: "pkg.Users"' | protoc -I. --encode=$Q reflection.proto > file_containing_symbol.binpb
echo 'file_by_filename: "a.proto"' | protoc -I. --encode=$Q reflection.proto > file_by_filename.binpb
echo 'list_services_response { service { name: "pkg.Users" } service { name: "pkg.Admin" } service { name: "grpc.reflection.v1.ServerReflection" } }' \
  | protoc -I. --encode=$R reflection.proto > list_services_response.binpb
echo 'file_descriptor_response { file_descriptor_proto: "\n\007a.proto" file_descriptor_proto: "\n\007b.proto\032\007a.proto" }' \
  | protoc -I. --encode=$R reflection.proto > file_descriptor_response.binpb
echo 'error_response { error_code: 5 error_message: "not found" }' | protoc -I. --encode=$R reflection.proto > error_response.binpb
```

## Schema (GRP-51 to GRP-55)

`users.proto` holds a package, a service of 2 methods, nested messages, a map field, a `oneof`, a
recursive message, options, default values, an enum and extensions. `users.binpb` is its
`FileDescriptorSet` (one file, without its imports):

```sh
protoc -I. -I/usr/include --descriptor_set_out=users.binpb users.proto
```
