module github.com/shiroemons/sqlite-silt/examples/go

go 1.22

require (
	github.com/mattn/go-sqlite3 v1.14.24
	github.com/shiroemons/sqlite-silt/sdks/go v0.0.0
)

replace github.com/shiroemons/sqlite-silt/sdks/go => ../../sdks/go
