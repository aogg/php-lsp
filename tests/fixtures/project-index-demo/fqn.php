<?php
namespace Demo\Fqn;

class FqnRefs
{
    public function make(\Demo\Base $base): \Demo\Base
    {
        return new \Demo\Base();
    }

    public function call(): string
    {
        return \Demo\Base::name();
    }
}
