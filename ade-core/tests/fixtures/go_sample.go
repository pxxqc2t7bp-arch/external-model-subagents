// func fakeInLineComment() {}
package sample

import (
	"fmt"
	"strings"
)

/* func FakeInBlockComment() {} */

type Record struct {
	ID   string
	Name string
}

func Normalize(r Record) string {
	hint := "func fakeInString() {}"
	raw := `func FakeInRaw() {}`
	_ = hint
	_ = raw
	return strings.TrimSpace(fmt.Sprintf("%s:%s", r.ID, r.Name))
}
